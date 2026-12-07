//! Resolve a reviewed item mapping to a digest-addressed T42 public thumbnail.
use oteryn_world::sprites::{Kind, public};
pub(super) use public::Mapping;
use std::path::Path;

pub(super) const KIND: &str = "Item.Sprite";

pub(super) async fn url(static_dir: &Path, commit: &str, mapping: &Mapping) -> Option<String> {
    public::url(static_dir, commit, Kind::Item, mapping).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::{Digest, Sha256};

    #[tokio::test]
    async fn sprite_requires_matching_world_manifest_and_bytes()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let commit = "a".repeat(40);
        let bytes = b"example thumbnail bytes";
        let sha = format!("{:x}", Sha256::digest(bytes));
        let file = format!("item-7-0-0-0-{sha}.webp");
        let manifest = serde_json::to_vec(&serde_json::json!({
            "format": 1,
            "game_commit": commit,
            "sources": {},
            "thumbnails": [{
                "request": {"kind": "item", "appearance_id": 7, "pattern": null},
                "pattern": [0, 0, 0], "file": file, "sha256": sha, "width": 32, "height": 32
            }],
        }))?;
        let digest = format!("{:x}", Sha256::digest(&manifest));
        let mapping: Mapping = serde_json::from_value(serde_json::json!({
            "appearance_id": 7, "manifest_sha256": digest
        }))?;
        let dir = root
            .path()
            .join("world-sprites")
            .join(&commit)
            .join(&digest);
        std::fs::create_dir_all(&dir)?;
        std::fs::write(dir.join("manifest.json"), manifest)?;
        std::fs::write(dir.join(&file), bytes)?;
        assert!(
            url(root.path(), &commit, &mapping)
                .await
                .is_some_and(|s| s.ends_with(&file))
        );
        assert!(url(root.path(), &"b".repeat(40), &mapping).await.is_none());
        std::fs::write(dir.join(&file), b"changed")?;
        assert!(url(root.path(), &commit, &mapping).await.is_none());
        Ok(())
    }
}
