//! What binaries embed instead of the manifest files matches those files.

use std::path::PathBuf;

use vibelang_api_manifest::canonical::{canonical_sha256_hex, sha256_hex};
use vibelang_api_manifest::conventions::ConventionsMetadata;
use vibelang_api_manifest::{
    CAPABILITY_METADATA_JSON, EFFECTIVE_METADATA_SHA256, INSTALLED_V2_MANIFEST_SHA256,
};

fn artifact(name: &str) -> Vec<u8> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("api").join(name);
    std::fs::read(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
}

#[test]
fn installed_v2_digest_is_the_digest_of_the_manifest_file() {
    assert_eq!(
        sha256_hex(&artifact("public-api-manifest-v2.json")),
        INSTALLED_V2_MANIFEST_SHA256
    );
}

#[test]
fn embedded_capability_metadata_is_the_effective_metadata_without_occurrences() {
    let mut complete: ConventionsMetadata =
        serde_json::from_slice(&artifact("effective-metadata-v1.json")).unwrap();
    complete.validate().unwrap();
    assert_eq!(canonical_sha256_hex(&complete).unwrap(), EFFECTIVE_METADATA_SHA256);

    complete.parameter_quantities.clear();
    complete.ugen_input_quantities.clear();
    complete.stats.insert("parameter_occurrences".into(), 0);
    complete.stats.insert("ugen_input_occurrences".into(), 0);

    let embedded: ConventionsMetadata = serde_json::from_str(CAPABILITY_METADATA_JSON).unwrap();
    embedded.validate().unwrap();
    assert_eq!(embedded, complete);
}
