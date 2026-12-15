pub mod manifest;

pub use manifest::{
    ArtifactVerificationError, Channel, ManifestTrustError, ReleaseArtifact, ReleaseManifest,
    SignedManifestEnvelope, TrustedKeySet, TrustedPublicKey, UpdateContext, verify_artifact_sha256,
    verify_signed_manifest,
};
