# Reference Content

This offline extractor implements the first SOURCE-PIPELINE slice of ADR 0042
and the [Non-native Reference Content Contract](../../../docs/contracts/NON_NATIVE_REFERENCE_CONTENT_CONTRACT.md).
It produces a private JSON snapshot of the integer IDs and explicit numeric
`weight`, `armor`, `defense` and `attack` attributes in the shared
`data/items/items.xml` source of the issue #1115 CrystalServer archive. Values are
source literals. The extractor expands inclusive ID ranges, orders facts by ID
and leaves absent attributes unset. It omits names, prose, nested attributes
outside the selected fields, other source files and inferred gameplay values.

Run from `portal-rs/` with the local owner-supplied archive. Keep the archive and
generated snapshot outside the repository, in a private working directory.

```sh
cargo run --locked -p oteryn-reference-content --bin reference-content-extract -- \
  --enable-reference-content data-global /path/to/crystalserver-main.zip
```

The command writes one JSON snapshot to standard output after complete
validation. The explicit flag enables extraction. The library's
`ExtractionMode` defaults to disabled. Choose `data-global` or `data-crystal`
for each run. Each profile must have files in its own tree. Both use the common
item XML, with separate snapshot and source-local identity scopes. No file from
either profile overlays the shared source or falls back to the other profile.

The extractor hashes the archive bytes before parsing. It accepts the flat
archive layout or a single `crystalserver-main/` wrapper. It bounds compressed
input at 128 MiB, total declared expanded bytes at 512 MiB, entries at 12,000,
and each declared entry at 64 MiB. Relative paths are bounded to 512 bytes and
24 components. It checks local and central ZIP header consistency and accepts
stored or deflated regular files and directory entries. Only the allowlisted
XML is inflated. Its declared and actual size must match within 16 MiB, with
UTF-8 decoding, up to 500,000 XML nodes, depth of 16 tree nodes and up to 65,536
normalized facts. DTDs, special files, duplicate paths and conflicting IDs fail
validation. The extractor has no network dependency at runtime.

`zip` validates ZIP headers and streams the selected member under the
extractor's byte limits. The crate disables default features and enables the
deflate backend it uses. `roxmltree` parses the XML with a node limit and DTDs
disabled. Both dependencies are pinned through `Cargo.lock` and used only
by the offline extractor. The generated archive and XML rejection tests cover
the input checks most sensitive to parser upgrades.

Each fact's `source_path_index` selects its literal archive member path in
`source_paths`. The fact's identity is the tuple of `reference_source_id`,
`source_artifact_sha256`, `source_profile_id`, `fact_family` and
`source_local_key`. SHA-256 over the RFC 8785 canonical facts array gives
`payload_digest`. SHA-256 over the canonical provenance fields, including that
digest, gives `reference_snapshot_id`. `extracted_at` records processing time
outside the snapshot identity. `transformation_digest` hashes the crate
manifest, library, archive reader and item normalizer in that order, each
prefixed with its byte length as an unsigned big-endian 64-bit integer.

Snapshots carry `NON_AUTHORITATIVE_REFERENCE`, unknown Oteryn applicability and
unverified publication rights. Completeness covers the selected XML fields only.
The output is for private offline use. There is no portal consumer, activation
path or public release gate in this slice. Public use requires separate rights
evidence for the exact material under ADR 0026.
