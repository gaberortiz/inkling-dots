//! Acquire the pinned noVNC package with registry SHA-512 validation.

use anyhow::{bail, Context, Result};
use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use clap::Parser;
use flate2::read::GzDecoder;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha512};
use std::fs;
use std::io::Cursor;
use std::path::{Component, Path, PathBuf};
use tar::Archive;

const DEFAULT_REGISTRY_URL: &str = "https://registry.npmjs.org/@novnc/novnc/1.7.0";
const DEFAULT_VERSION: &str = "1.7.0";
const DEFAULT_PACKAGE: &str = "@novnc/novnc";

#[derive(Parser, Debug)]
#[command(name = "fetch-novnc", about = "Download and SHA-512 verify noVNC")]
struct Args {
    /// npm registry metadata URL for @novnc/novnc
    #[arg(long, default_value = DEFAULT_REGISTRY_URL)]
    registry_url: String,

    /// Destination directory for extracted noVNC static files
    #[arg(long, default_value = "app/static/novnc")]
    dest: PathBuf,

    /// Path to write/read novnc-integrity.json
    #[arg(long, default_value = "app/novnc-integrity.json")]
    integrity_file: PathBuf,
}

#[derive(Debug, Deserialize)]
struct RegistryMetadata {
    dist: RegistryDist,
}

#[derive(Debug, Deserialize)]
struct RegistryDist {
    tarball: String,
    integrity: String,
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
struct IntegrityRecord {
    package: String,
    version: String,
    integrity: String,
}

/// Verify an SRI `sha512-<base64>` digest against raw archive bytes.
pub fn verify_sri_sha512(archive: &[u8], sri: &str) -> Result<()> {
    let (alg, expected) = sri
        .split_once('-')
        .context("invalid SRI integrity string (missing '-')")?;
    if alg != "sha512" {
        bail!("unsupported integrity algorithm {alg:?}, expected sha512");
    }
    let digest = Sha512::digest(archive);
    let actual = STANDARD.encode(digest);
    if actual != expected {
        bail!("noVNC archive integrity mismatch");
    }
    Ok(())
}

/// Extract `package/...` entries from a `.tar.gz` archive into `dest`, stripping `package/`
/// and rejecting any path traversal attempts.
pub fn extract_novnc_tarball(archive: &[u8], dest: &Path) -> Result<usize> {
    fs::create_dir_all(dest)?;
    let gz = GzDecoder::new(Cursor::new(archive));
    let mut tar = Archive::new(gz);
    let mut count = 0usize;

    for entry in tar.entries()? {
        let mut entry = entry?;
        let raw_path = entry.path()?.into_owned();
        let Ok(stripped) = raw_path.strip_prefix("package") else {
            continue;
        };
        if stripped.as_os_str().is_empty() {
            continue;
        }
        // Reject any `..` or absolute/root components (equivalent to tarfile filter='data' path safety).
        if stripped.components().any(|c| {
            matches!(
                c,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        }) {
            bail!("unsafe path in noVNC tarball: {}", raw_path.display());
        }
        let target = dest.join(stripped);
        if entry.header().entry_type().is_dir() {
            fs::create_dir_all(&target)?;
        } else if entry.header().entry_type().is_file() {
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)?;
            }
            entry.unpack(&target)?;
            count += 1;
        }
    }
    Ok(count)
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .build()?;

    let metadata: RegistryMetadata = client
        .get(&args.registry_url)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;

    let archive = client
        .get(&metadata.dist.tarball)
        .send()
        .await?
        .error_for_status()?
        .bytes()
        .await?;

    verify_sri_sha512(&archive, &metadata.dist.integrity)?;

    // If a pinned integrity file already exists, also verify against it.
    if args.integrity_file.is_file() {
        let raw = fs::read_to_string(&args.integrity_file)?;
        if let Ok(pinned) = serde_json::from_str::<IntegrityRecord>(&raw) {
            verify_sri_sha512(&archive, &pinned.integrity)?;
        }
    }

    extract_novnc_tarball(&archive, &args.dest)?;

    let record = IntegrityRecord {
        package: DEFAULT_PACKAGE.to_string(),
        version: DEFAULT_VERSION.to_string(),
        integrity: metadata.dist.integrity,
    };
    if let Some(parent) = args.integrity_file.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(
        &args.integrity_file,
        format!("{}\n", serde_json::to_string_pretty(&record)?),
    )?;

    println!("noVNC {DEFAULT_VERSION} downloaded and SHA512 verified");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::write::GzEncoder;
    use flate2::Compression;
    use tar::{Builder, Header};

    #[test]
    fn sri_sha512_verifies_valid_and_rejects_tampered() {
        let data = b"hello novnc";
        let digest = STANDARD.encode(Sha512::digest(data));
        let sri = format!("sha512-{digest}");
        assert!(verify_sri_sha512(data, &sri).is_ok());
        assert!(verify_sri_sha512(b"tampered", &sri).is_err());
        assert!(verify_sri_sha512(data, "sha256-abc").is_err());
    }

    #[test]
    fn extract_strips_package_prefix() {
        let mut tar_buf = Vec::new();
        {
            let enc = GzEncoder::new(&mut tar_buf, Compression::default());
            let mut builder = Builder::new(enc);
            let content = b"console.log('rfb');";
            let mut header = Header::new_gnu();
            header.set_size(content.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder
                .append_data(&mut header, "package/core/rfb.js", &content[..])
                .unwrap();

            let mut other = Header::new_gnu();
            other.set_size(2);
            other.set_mode(0o644);
            other.set_cksum();
            builder
                .append_data(&mut other, "outside/ignored.txt", &b"hi"[..])
                .unwrap();

            builder.into_inner().unwrap().finish().unwrap();
        }

        let tmp = std::env::temp_dir().join(format!("novnc-extract-{}", uuid::Uuid::new_v4()));
        let count = extract_novnc_tarball(&tar_buf, &tmp).unwrap();
        assert_eq!(count, 1);
        assert!(tmp.join("core/rfb.js").is_file());
        assert!(!tmp.join("outside").exists());
        let _ = fs::remove_dir_all(&tmp);
    }
}
