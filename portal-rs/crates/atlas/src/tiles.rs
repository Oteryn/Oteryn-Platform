//! Offline minimap pipeline for a pinned world version.
//!
//! Input is a directory of `minimap-32-<x>-<y>-<floor>-<hash>.bmp.lzma`
//! chunks. Game coordinates are in 32-world-unit steps. Output is
//! `<version>/<floor>/<z>/<x>/<y>.webp`, with local tile coordinates and z=0
//! the smallest level. Edge tiles are transparently padded to 256 square pixels.
//! Only manifests published by a successful build should be activated by the caller.

use std::{
    collections::BTreeMap,
    fs,
    io::{self, Cursor, Read, Write},
    path::{Path, PathBuf},
};

use image::{ImageEncoder, ImageFormat, ImageReader, RgbaImage, imageops};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const TILE_SIZE: u32 = 256;
const MAX_BYTES: usize = 256 * 1024 * 1024;
const MAX_PIXELS: u64 = 64 * 1024 * 1024;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// Explicit runtime feature flag; no input or output is accessed when disabled.
#[derive(Debug, Default, Clone, Copy)]
pub struct TilePipeline {
    pub enabled: bool,
}

impl TilePipeline {
    pub fn configured() -> Self {
        Self {
            enabled: crate::config::Flags::configured().viewer,
        }
    }
}

/// Source of NPC markers for a pinned world version.
pub trait MarkerSource {
    fn npc_placements(&self, world_version: &str) -> Result<Vec<NpcMarker>>;
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct NpcMarker {
    pub entity_key: String,
    pub x: u32,
    pub y: u32,
    pub floor: u8,
}

/// Native pixel bounds; maxima are exclusive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bounds {
    pub min_x: u32,
    pub min_y: u32,
    pub max_x: u32,
    pub max_y: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Level {
    pub z: u32,
    pub width: u32,
    pub height: u32,
    pub columns: u32,
    pub rows: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tile {
    pub path: String,
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub format_version: u32,
    pub world_version: String,
    pub floor: u8,
    pub tile_size: u32,
    pub bounds: Bounds,
    pub levels: Vec<Level>,
    pub tiles: Vec<Tile>,
}

/// On-disk floor manifest. Only explicitly approved release placements are public.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct FloorManifest {
    #[serde(flatten)]
    pub tiles: Manifest,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub published_markers: Vec<PublishedMarker>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PublishedMarker {
    #[serde(flatten)]
    pub marker: NpcMarker,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placement_key: Option<String>,
}

#[derive(Debug)]
pub enum BuildError {
    Disabled,
    InvalidVersion,
    Placements(Box<dyn std::error::Error + Send + Sync>),
    Tiles(Box<dyn std::error::Error + Send + Sync>),
    ViewerRejected(PathBuf),
    Output(io::Error),
}

impl std::fmt::Display for BuildError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Disabled => f.write_str("atlas tiles are disabled"),
            Self::InvalidVersion => {
                f.write_str("expected a full lowercase hexadecimal world commit")
            }
            Self::Placements(error) => write!(f, "invalid NPC placements input: {error}"),
            Self::Tiles(error) => write!(f, "minimap build failed: {error}"),
            Self::ViewerRejected(path) => write!(f, "viewer rejected {}", path.display()),
            Self::Output(error) => write!(f, "atlas output: {error}"),
        }
    }
}

impl std::error::Error for BuildError {}

#[derive(Debug, Default)]
pub struct BuildReport {
    pub manifests: Vec<Manifest>,
    pub files_written: usize,
    pub files_unchanged: usize,
}

#[derive(Debug)]
struct Chunk {
    x: u32,
    y: u32,
    image: RgbaImage,
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

/// Build a new version under the private Atlas root. The placement input is a JSON
/// array of npc-placements records from the same pinned release as the minimap.
/// The release operator marks reviewed public records with `"publishable": true`
/// and can supply their World import identity as `key` (a string or integer).
/// Older inputs without a key are matched to active vetoes by NPC and cell.
/// The viewer requires the same active commit and a public NPC target.
pub async fn build_release(
    config: TilePipeline,
    input: &Path,
    placements: &Path,
    output: &Path,
    world_version: &str,
) -> std::result::Result<BuildReport, BuildError> {
    if !config.enabled {
        return Err(BuildError::Disabled);
    }
    if !matches!(world_version.len(), 40 | 64)
        || !world_version
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(BuildError::InvalidVersion);
    }
    let markers = read_placements(placements).map_err(BuildError::Placements)?;
    let destination = output.join(world_version);
    match fs::symlink_metadata(&destination) {
        Ok(_) => {
            return Err(BuildError::Output(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("{} already exists", destination.display()),
            )));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(BuildError::Output(error)),
    }
    fs::create_dir_all(output).map_err(BuildError::Output)?;
    let staging = output.join(format!(".atlas-build-{}", uuid::Uuid::now_v7()));
    fs::create_dir(&staging).map_err(BuildError::Output)?;

    let result = async {
        let (report, manifests) =
            render(config, input, &staging, world_version, &markers).map_err(BuildError::Tiles)?;
        for expected in manifests {
            let floor = expected.tiles.floor;
            let directory = staging.join(world_version).join(floor.to_string());
            let actual = crate::web::read_manifest(&staging, world_version, floor).await;
            if actual.as_ref() != Some(&expected) {
                return Err(BuildError::ViewerRejected(directory.join("manifest.json")));
            }
            for tile in &expected.tiles.tiles {
                let path = directory.join(&tile.path);
                if crate::web::read_tile(&path, &tile.sha256).await.is_none() {
                    return Err(BuildError::ViewerRejected(path));
                }
            }
        }
        fs::rename(staging.join(world_version), destination).map_err(BuildError::Output)?;
        Ok(report)
    }
    .await;
    let _ = fs::remove_dir_all(&staging);
    result
}

fn read_placements(path: &Path) -> Result<Vec<PublishedMarker>> {
    const LIMIT: u64 = 8 * 1024 * 1024;
    let mut bytes = Vec::new();
    fs::File::open(path)?
        .take(LIMIT + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > LIMIT {
        return Err(invalid("placements exceed byte limit").into());
    }
    let records: Vec<serde_json::Value> = serde_json::from_slice(&bytes)?;
    let mut markers = records
        .iter()
        .enumerate()
        .map(|(index, record)| {
            crate::web::placement_marker(record)
                .filter(|marker| {
                    !marker.entity_key.trim().is_empty()
                        && !marker.entity_key.chars().any(char::is_control)
                })
                .map(|marker| {
                    (
                        record
                            .get("publishable")
                            .and_then(serde_json::Value::as_bool),
                        marker,
                        record.get("key"),
                    )
                })
                .ok_or_else(|| invalid(&format!("invalid placement at array index {index}")))
        })
        .collect::<io::Result<Vec<_>>>()?
        .into_iter()
        .filter(|(publishable, _, _)| *publishable == Some(true))
        .map(|(_, marker, key)| {
            let placement_key = match key {
                None => None,
                Some(serde_json::Value::String(key))
                    if !key.trim().is_empty() && !key.chars().any(char::is_control) =>
                {
                    Some(key.clone())
                }
                Some(serde_json::Value::Number(key)) if key.is_i64() || key.is_u64() => {
                    Some(key.to_string())
                }
                Some(_) => return Err(invalid("invalid approved placement key")),
            };
            Ok(PublishedMarker {
                marker,
                placement_key,
            })
        })
        .collect::<io::Result<Vec<_>>>()?;
    let cell_order =
        |marker: &PublishedMarker| (marker.marker.floor, marker.marker.x, marker.marker.y);
    markers.sort_unstable_by(|a, b| {
        (cell_order(a), &a.marker.entity_key, &a.placement_key).cmp(&(
            cell_order(b),
            &b.marker.entity_key,
            &b.placement_key,
        ))
    });
    markers.dedup();
    Ok(markers)
}

/// Decode and render all floors in deterministic order. The caller owns exclusive
/// access to this version's output directory until the import is activated.
/// No database, network access or world activation occurs here.
pub fn build(
    config: TilePipeline,
    input: &Path,
    output: &Path,
    world_version: &str,
) -> Result<BuildReport> {
    render(config, input, output, world_version, &[]).map(|(report, _)| report)
}

fn render(
    config: TilePipeline,
    input: &Path,
    output: &Path,
    world_version: &str,
    markers: &[PublishedMarker],
) -> Result<(BuildReport, Vec<FloorManifest>)> {
    if !config.enabled {
        return Err(
            io::Error::new(io::ErrorKind::PermissionDenied, "atlas tiles are disabled").into(),
        );
    }
    if world_version.is_empty()
        || world_version.len() > 128
        || !world_version
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(invalid("invalid world version path component").into());
    }
    let mut paths = fs::read_dir(input)?
        .map(|entry| entry.map(|e| e.path()))
        .collect::<io::Result<Vec<_>>>()?;
    paths.sort();
    let mut floors: BTreeMap<u8, Vec<Chunk>> = BTreeMap::new();
    let mut total_pixels = 0_u64;
    let mut chunk_count = 0_usize;
    for path in paths {
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if !name.starts_with("minimap-") {
            continue;
        }
        let (x, y, floor) = parse_name(name)?;
        if !fs::symlink_metadata(&path)?.file_type().is_file() {
            return Err(invalid("minimap input must be a regular file").into());
        }
        chunk_count += 1;
        if chunk_count > 4096 {
            return Err(invalid("input exceeds chunk limit").into());
        }
        let (image, framed) = decode(&path)?;
        // Unframed BMPs already use native coordinates.
        let (x, y) = if framed {
            let world = |value: u32| {
                value
                    .checked_mul(32)
                    .ok_or_else(|| invalid("map coordinate overflow"))
            };
            (world(x)?, world(y)?)
        } else {
            (x, y)
        };
        total_pixels += u64::from(image.width()) * u64::from(image.height());
        if total_pixels > MAX_PIXELS {
            return Err(invalid("input exceeds pixel limit").into());
        }
        floors.entry(floor).or_default().push(Chunk { x, y, image });
    }
    if floors.is_empty() {
        return Err(invalid("no minimap chunks found").into());
    }
    // Validate every floor before writing any output.
    let bounds = floors
        .iter()
        .map(|(&floor, chunks)| Ok((floor, floor_bounds(chunks)?)))
        .collect::<Result<BTreeMap<_, _>>>()?;
    let mut report = BuildReport::default();
    let mut manifests = Vec::new();
    for (floor, chunks) in floors {
        let bounds = bounds
            .get(&floor)
            .ok_or_else(|| invalid("missing floor bounds"))?
            .clone();
        let mut map = RgbaImage::new(bounds.max_x - bounds.min_x, bounds.max_y - bounds.min_y);
        for chunk in chunks {
            imageops::replace(
                &mut map,
                &chunk.image,
                i64::from(chunk.x - bounds.min_x),
                i64::from(chunk.y - bounds.min_y),
            );
        }
        let directory = output.join(world_version).join(floor.to_string());
        let mut pyramid = vec![map];
        while let Some(previous) = pyramid.last() {
            let (w, h) = previous.dimensions();
            if w <= TILE_SIZE && h <= TILE_SIZE {
                break;
            }
            pyramid.push(imageops::resize(
                previous,
                w.div_ceil(2),
                h.div_ceil(2),
                imageops::FilterType::Triangle,
            ));
        }
        let mut manifest = Manifest {
            format_version: 1,
            world_version: world_version.to_owned(),
            floor,
            tile_size: TILE_SIZE,
            bounds,
            levels: Vec::new(),
            tiles: Vec::new(),
        };
        for (z, map) in pyramid.iter().rev().enumerate() {
            let level = Level {
                z: z as u32,
                width: map.width(),
                height: map.height(),
                columns: map.width().div_ceil(TILE_SIZE),
                rows: map.height().div_ceil(TILE_SIZE),
            };
            for x in 0..level.columns {
                for y in 0..level.rows {
                    let crop = imageops::crop_imm(
                        map,
                        x * TILE_SIZE,
                        y * TILE_SIZE,
                        TILE_SIZE.min(map.width() - x * TILE_SIZE),
                        TILE_SIZE.min(map.height() - y * TILE_SIZE),
                    )
                    .to_image();
                    let mut tile = RgbaImage::new(TILE_SIZE, TILE_SIZE);
                    imageops::replace(&mut tile, &crop, 0, 0);
                    let mut bytes = Vec::new();
                    image::codecs::webp::WebPEncoder::new_lossless(&mut bytes).write_image(
                        tile.as_raw(),
                        TILE_SIZE,
                        TILE_SIZE,
                        image::ExtendedColorType::Rgba8,
                    )?;
                    let path = format!("{z}/{x}/{y}.webp");
                    write_changed(&directory.join(&path), &bytes, &mut report)?;
                    manifest.tiles.push(Tile {
                        path,
                        sha256: hash(&bytes),
                    });
                }
            }
            manifest.levels.push(level);
        }
        let markers = markers
            .iter()
            .filter(|marker| {
                marker.marker.floor == floor
                    && crate::web::contains(&manifest.bounds, marker.marker.x, marker.marker.y)
            })
            .cloned()
            .collect();
        let floor_manifest = FloorManifest {
            tiles: manifest,
            published_markers: markers,
        };
        write_changed(
            &directory.join("manifest.json"),
            &serde_json::to_vec_pretty(&floor_manifest)?,
            &mut report,
        )?;
        report.manifests.push(floor_manifest.tiles.clone());
        manifests.push(floor_manifest);
    }
    Ok((report, manifests))
}

fn parse_name(name: &str) -> Result<(u32, u32, u8)> {
    let stem = name
        .strip_prefix("minimap-32-")
        .and_then(|name| name.strip_suffix(".bmp.lzma"))
        .ok_or_else(|| invalid("invalid minimap filename"))?;
    let parts: Vec<_> = stem.split('-').collect();
    if parts.len() != 4
        || ![40, 64].contains(&parts[3].len())
        || !parts[3].bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err(invalid("invalid minimap coordinates or hash").into());
    }
    Ok((parts[0].parse()?, parts[1].parse()?, parts[2].parse()?))
}

fn floor_bounds(chunks: &[Chunk]) -> Result<Bounds> {
    let mut bounds = Bounds {
        min_x: u32::MAX,
        min_y: u32::MAX,
        max_x: 0,
        max_y: 0,
    };
    for (i, chunk) in chunks.iter().enumerate() {
        let max_x = chunk
            .x
            .checked_add(chunk.image.width())
            .ok_or_else(|| invalid("map coordinate overflow"))?;
        let max_y = chunk
            .y
            .checked_add(chunk.image.height())
            .ok_or_else(|| invalid("map coordinate overflow"))?;
        for other in &chunks[..i] {
            if u64::from(chunk.x) < u64::from(other.x) + u64::from(other.image.width())
                && u64::from(other.x) < u64::from(max_x)
                && u64::from(chunk.y) < u64::from(other.y) + u64::from(other.image.height())
                && u64::from(other.y) < u64::from(max_y)
            {
                return Err(invalid("overlapping minimap chunks").into());
            }
        }
        bounds.min_x = bounds.min_x.min(chunk.x);
        bounds.min_y = bounds.min_y.min(chunk.y);
        bounds.max_x = bounds.max_x.max(max_x);
        bounds.max_y = bounds.max_y.max(max_y);
    }
    if u64::from(bounds.max_x - bounds.min_x) * u64::from(bounds.max_y - bounds.min_y) > MAX_PIXELS
    {
        return Err(invalid("floor exceeds pixel limit").into());
    }
    Ok(bounds)
}

struct BoundedBuffer(Vec<u8>);
impl Write for BoundedBuffer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > MAX_BYTES.saturating_sub(self.0.len()) {
            return Err(invalid("decoded BMP exceeds byte limit"));
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn game_payload(raw: &[u8]) -> Result<Option<&[u8]>> {
    let start = raw.iter().position(|&byte| byte != 0).unwrap_or(raw.len());
    let Some(mut payload) = raw[start..].strip_prefix(&[0x70, 0x0a]) else {
        return Ok(None);
    };
    // Game stores two variable-length integers before the LZMA-alone header.
    for _ in 0..2 {
        let end = payload
            .iter()
            .position(|byte| byte & 0x80 == 0)
            .ok_or_else(|| invalid("truncated minimap framing"))?;
        payload = &payload[end + 1..];
    }
    if payload.len() < 13 {
        return Err(invalid("truncated LZMA header").into());
    }
    Ok(Some(payload))
}

fn decode(path: &Path) -> Result<(RgbaImage, bool)> {
    let mut compressed = Vec::new();
    fs::File::open(path)?
        .take(MAX_BYTES as u64 + 1)
        .read_to_end(&mut compressed)?;
    if compressed.len() > MAX_BYTES {
        return Err(invalid("compressed minimap exceeds byte limit").into());
    }
    let game = game_payload(&compressed)?;
    let mut bmp = BoundedBuffer(Vec::new());
    lzma_rs::lzma_decompress_with_options(
        &mut Cursor::new(game.unwrap_or(&compressed)),
        &mut bmp,
        &lzma_rs::decompress::Options {
            // Game's size field is not the BMP length. Decode to the end marker.
            unpacked_size: if game.is_some() {
                lzma_rs::decompress::UnpackedSize::ReadHeaderButUseProvided(None)
            } else {
                Default::default()
            },
            memlimit: Some(MAX_BYTES),
            ..Default::default()
        },
    )?;
    let mut reader = ImageReader::with_format(Cursor::new(bmp.0), ImageFormat::Bmp);
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(MAX_PIXELS * 4);
    limits.max_image_width = Some(MAX_PIXELS as u32);
    limits.max_image_height = Some(MAX_PIXELS as u32);
    reader.limits(limits);
    let image = reader.decode()?.to_rgba8();
    if image.width() == 0
        || image.height() == 0
        || u64::from(image.width()) * u64::from(image.height()) > MAX_PIXELS
    {
        return Err(invalid("invalid minimap dimensions").into());
    }
    Ok((image, game.is_some()))
}

fn hash(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn write_changed(path: &Path, bytes: &[u8], report: &mut BuildReport) -> Result<()> {
    match fs::read(path) {
        Ok(existing) if hash(&existing) == hash(bytes) => {
            report.files_unchanged += 1;
            return Ok(());
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let parent = path
        .parent()
        .ok_or_else(|| invalid("output path has no parent"))?;
    fs::create_dir_all(parent)?;
    let temporary: PathBuf = path.with_extension("tmp");
    fs::write(&temporary, bytes)?;
    fs::rename(temporary, path)?;
    report.files_written += 1;
    Ok(())
}

#[cfg(test)]
#[path = "tiles/tests.rs"]
mod tests;

#[cfg(test)]
mod release_tests {
    use super::*;
    use image::{DynamicImage, Rgba};

    const VERSION: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const ENABLED: TilePipeline = TilePipeline { enabled: true };

    #[tokio::test]
    async fn atlas_release_round_trips_through_viewer() -> Result<()> {
        let root = tempfile::tempdir()?;
        let input = root.path().join("minimap");
        let placements = root.path().join("placements.json");
        let output = root.path().join("atlas");
        fs::create_dir(&input)?;
        let color = Rgba([12, 34, 56, 255]);
        let mut bmp = Cursor::new(Vec::new());
        DynamicImage::ImageRgba8(RgbaImage::from_pixel(257, 2, color))
            .write_to(&mut bmp, ImageFormat::Bmp)?;
        let mut compressed = Vec::new();
        lzma_rs::lzma_compress(&mut Cursor::new(bmp.into_inner()), &mut compressed)?;
        fs::write(
            input.join(format!(
                "minimap-32-100-200-7-{}.bmp.lzma",
                hash(&compressed)
            )),
            compressed,
        )?;
        fs::write(
            &placements,
            br#"[
                {"key":42,"publishable":true,"declaration":{"npc":"keeper","cell":{"x":100,"y":200,"floor":7}}},
                {"declaration":{"npc":"keeper","cell":{"x":101,"y":200,"floor":7}}},
                {"publishable":false,"declaration":{"npc":"keeper","cell":{"x":102,"y":200,"floor":7}}},
                {"publishable":"true","declaration":{"npc":"keeper","cell":{"x":103,"y":200,"floor":7}}}
            ]"#,
        )?;

        let report = build_release(ENABLED, &input, &placements, &output, VERSION).await?;
        let manifest = crate::web::read_manifest(&output, VERSION, 7)
            .await
            .ok_or_else(|| invalid("missing viewer manifest"))?;
        assert_eq!(report.manifests, vec![manifest.tiles.clone()]);
        assert_eq!(manifest.tiles.levels.len(), 2);
        assert_eq!(manifest.tiles.tiles.len(), 3);
        assert_eq!(
            manifest.published_markers,
            vec![PublishedMarker {
                marker: NpcMarker {
                    entity_key: "keeper".into(),
                    x: 100,
                    y: 200,
                    floor: 7,
                },
                placement_key: Some("42".into()),
            }]
        );
        let tile = &manifest.tiles.tiles[0];
        let path = output.join(VERSION).join("7").join(&tile.path);
        let bytes = crate::web::read_tile(&path, &tile.sha256)
            .await
            .ok_or_else(|| invalid("missing viewer tile"))?;
        let image = image::load_from_memory_with_format(&bytes, ImageFormat::WebP)?.to_rgba8();
        assert_eq!(image.dimensions(), (256, 256));
        assert_eq!(*image.get_pixel(0, 0), color);
        Ok(())
    }

    #[tokio::test]
    async fn atlas_release_rejects_bad_inputs_with_typed_errors() -> Result<()> {
        let root = tempfile::tempdir()?;
        let placements = root.path().join("placements.json");
        let output = root.path().join("atlas");
        fs::write(
            &placements,
            br#"[{"declaration":{"npc":"keeper","cell":{"x":100,"y":200,"floor":256}}}]"#,
        )?;
        let result = build_release(ENABLED, root.path(), &placements, &output, VERSION).await;
        assert!(matches!(result, Err(BuildError::Placements(_))));
        assert!(!output.exists());

        fs::write(&placements, b"[]")?;
        let result = build_release(ENABLED, root.path(), &placements, &output, VERSION).await;
        assert!(matches!(result, Err(BuildError::Tiles(_))));
        assert!(fs::read_dir(output)?.next().is_none());
        Ok(())
    }
}
