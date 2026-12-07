//! Validated reader for immutable, publicly released sprite manifests.
use super::{Kind, MANIFEST_BYTES, Manifest, Request};
use crate::Entity;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap},
    path::{Path, PathBuf},
};
use tokio::io::AsyncReadExt;

/// Reviewed entity mappings use the public entity key and select a manifest by digest.
pub fn mapping_family(entity_kind: &str) -> Option<(&'static str, Kind)> {
    match entity_kind {
        "Item" => Some(("Item.Sprite", Kind::Item)),
        "Creature" => Some(("Creature.Sprite", Kind::Creature)),
        "NPC" => Some(("NPC.Sprite", Kind::Creature)),
        _ => None,
    }
}

pub fn configured_static_dir() -> PathBuf {
    std::env::var_os("OTERYN_STATIC_DIR").map_or_else(|| "static".into(), Into::into)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Mapping {
    appearance_id: u32,
    manifest_sha256: String,
}

fn hash(s: &str, len: usize) -> bool {
    s.len() == len
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

async fn read(path: &Path, limit: u64) -> Option<Vec<u8>> {
    let file = tokio::fs::File::open(path).await.ok()?;
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes).await.ok()?;
    (bytes.len() as u64 <= limit).then_some(bytes)
}

struct Catalog {
    relative: String,
    directory: PathBuf,
    thumbnails: BTreeMap<Request, Option<super::Thumbnail>>,
}

impl Catalog {
    async fn open(static_dir: &Path, commit: &str, manifest_hash: &str) -> Option<Self> {
        if !hash(commit, 40) || !hash(manifest_hash, 64) {
            return None;
        }
        let relative = format!("world-sprites/{commit}/{manifest_hash}");
        let directory = static_dir.join(&relative);
        let bytes = read(&directory.join("manifest.json"), MANIFEST_BYTES).await?;
        if format!("{:x}", Sha256::digest(&bytes)) != manifest_hash {
            return None;
        }
        let manifest: Manifest = serde_json::from_slice(&bytes).ok()?;
        if manifest.format != 1 || manifest.game_commit != commit {
            return None;
        }
        let mut thumbnails = BTreeMap::new();
        for image in manifest.thumbnails {
            thumbnails
                .entry(image.request)
                .and_modify(|entry| *entry = None)
                .or_insert(Some(image));
        }
        Some(Self {
            relative,
            directory,
            thumbnails,
        })
    }

    async fn url(&self, kind: Kind, appearance_id: u32) -> Option<String> {
        if appearance_id == 0 {
            return None;
        }
        let request = Request {
            kind,
            appearance_id,
            pattern: None,
        };
        let image = self.thumbnails.get(&request)?.as_ref()?;
        if !hash(&image.sha256, 64) {
            return None;
        }
        let [x, y, z] = image.pattern;
        let file = format!(
            "{}-{appearance_id}-{x}-{y}-{z}-{}.webp",
            kind.label(),
            image.sha256
        );
        if image.file != file {
            return None;
        }
        let bytes = read(&self.directory.join(&file), 1024 * 1024).await?;
        (format!("{:x}", Sha256::digest(bytes)) == image.sha256)
            .then(|| format!("/static/{}/{file}", self.relative))
    }
}

pub async fn url(static_dir: &Path, commit: &str, kind: Kind, mapping: &Mapping) -> Option<String> {
    Catalog::open(static_dir, commit, &mapping.manifest_sha256)
        .await?
        .url(kind, mapping.appearance_id)
        .await
}

/// Resolve approved mappings from one world version, opening each manifest once per call.
pub async fn entity_urls<'a>(
    static_dir: &Path,
    commit: &str,
    version: uuid::Uuid,
    entity_kind: &str,
    mappings: impl IntoIterator<Item = &'a Entity>,
) -> HashMap<String, String> {
    let Some((family, kind)) = mapping_family(entity_kind) else {
        return HashMap::new();
    };
    let mut manifests = BTreeMap::<_, Vec<_>>::new();
    for entity in mappings {
        if entity.kind == family
            && entity.version_id == version
            && let Ok(mapping) = Mapping::deserialize(&entity.data)
        {
            manifests
                .entry(mapping.manifest_sha256)
                .or_default()
                .push((&entity.key, mapping.appearance_id));
        }
    }
    let mut urls = HashMap::new();
    for (digest, mappings) in manifests {
        let Some(catalog) = Catalog::open(static_dir, commit, &digest).await else {
            continue;
        };
        let mut appearances = HashMap::new();
        for (key, id) in mappings {
            if let std::collections::hash_map::Entry::Vacant(entry) = appearances.entry(id) {
                entry.insert(catalog.url(kind, id).await);
            }
            if let Some(Some(url)) = appearances.get(&id) {
                urls.insert(key.clone(), url.clone());
            }
        }
    }
    urls
}

#[cfg(test)]
mod tests {
    use super::*;

    // Produce a real WebP and two manifests for the same game commit. Leaving the
    // old directory present proves selection is by the published digest.
    fn publish(
        root: &Path,
        commit: &str,
        version_id: uuid::Uuid,
        shade: u8,
    ) -> Result<(Entity, PathBuf), Box<dyn std::error::Error>> {
        use image::{ExtendedColorType, codecs::webp::WebPEncoder};

        let mut bytes = Vec::new();
        WebPEncoder::new_lossless(&mut bytes).encode(
            &[shade, 0, 0, 255],
            1,
            1,
            ExtendedColorType::Rgba8,
        )?;
        let sha = format!("{:x}", Sha256::digest(&bytes));
        let file = format!("creature-7-0-0-0-{sha}.webp");
        let manifest = serde_json::to_vec(&serde_json::json!({
            "format": 1, "game_commit": commit, "sources": {},
            "thumbnails": [{
                "request": {"kind": "creature", "appearance_id": 7, "pattern": null},
                "pattern": [0, 0, 0], "file": file, "sha256": sha, "width": 1, "height": 1
            }]
        }))?;
        let digest = format!("{:x}", Sha256::digest(&manifest));
        let directory = root.join("world-sprites").join(commit).join(&digest);
        std::fs::create_dir_all(&directory)?;
        std::fs::write(directory.join("manifest.json"), manifest)?;
        let asset = directory.join(file);
        std::fs::write(&asset, bytes)?;
        Ok((
            Entity {
                version_id,
                kind: "NPC.Sprite".into(),
                key: "guide".into(),
                data: serde_json::json!({"appearance_id": 7, "manifest_sha256": digest}),
            },
            asset,
        ))
    }

    #[tokio::test]
    async fn t42_thumbnail_rotation_and_missing_asset() -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let commit = "a".repeat(40);
        let first = uuid::Uuid::now_v7();
        let second = uuid::Uuid::now_v7();
        let (old, old_asset) = publish(root.path(), &commit, first, 1)?;
        let (new, new_asset) = publish(root.path(), &commit, second, 2)?;
        let mappings = [&old, &new];
        let old_urls = entity_urls(root.path(), &commit, first, "NPC", mappings).await;
        let new_urls = entity_urls(root.path(), &commit, second, "NPC", mappings).await;
        for (urls, asset) in [(&old_urls, &old_asset), (&new_urls, &new_asset)] {
            let expected = format!("/static/{}", asset.strip_prefix(root.path())?.display());
            assert_eq!(urls.get("guide"), Some(&expected));
        }
        assert_ne!(old_urls, new_urls);
        std::fs::remove_file(new_asset)?;
        assert!(
            entity_urls(root.path(), &commit, second, "NPC", mappings)
                .await
                .is_empty()
        );
        assert!(old_asset.exists());
        Ok(())
    }
}
