use std::sync::OnceLock;
use std::time::Duration;

use opendal::Operator;
use opendal::layers::LoggingLayer;

use crate::AppResult;
use crate::config::StorageConfig;

static STORAGE: OnceLock<PreparedStorage> = OnceLock::new();

pub(crate) struct PreparedStorage {
    #[cfg(windows)]
    filesystem: bool,
    operator: Operator,
    redirect: Option<RedirectConfig>,
}

struct RedirectConfig {
    presign_expiry: Duration,
}

/// Initialize the global storage operator from configuration.
/// Must be called once at startup after config is loaded.
pub fn init(config: &StorageConfig) -> AppResult<()> {
    PreparedStorage::prepare(config)?.install()
}

impl PreparedStorage {
    pub(crate) fn prepare(config: &StorageConfig) -> AppResult<Self> {
        if matches!(config, StorageConfig::S3 { .. }) {
            opendal::install_default();
        }

        let op = build_operator(config)?;
        let redirect = match config {
            StorageConfig::S3 {
                redirect,
                presign_expiry,
                ..
            } if *redirect => Some(RedirectConfig {
                presign_expiry: Duration::from_secs(*presign_expiry),
            }),
            _ => None,
        };
        Ok(Self {
            #[cfg(windows)]
            filesystem: matches!(config, StorageConfig::Fs { .. }),
            operator: op,
            redirect,
        })
    }

    pub(crate) fn install(self) -> AppResult<()> {
        STORAGE
            .set(self)
            .map_err(|_| crate::AppError::public("Storage operator already initialized"))
    }
}

pub(crate) fn is_initialized() -> bool {
    STORAGE.get().is_some()
}

/// Get the global storage operator.
pub fn operator() -> &'static Operator {
    &STORAGE
        .get()
        .expect("Storage operator not initialized. Call storage::init() first.")
        .operator
}

/// Whether redirect mode is enabled (S3 with presigned URLs).
pub fn is_redirect_enabled() -> bool {
    STORAGE
        .get()
        .is_some_and(|storage| storage.redirect.is_some())
}

/// Generate a presigned URL for reading the given key.
/// Returns `None` if redirect is not enabled.
pub async fn presign_read(key: &str) -> AppResult<Option<String>> {
    let Some(config) = STORAGE.get().and_then(|storage| storage.redirect.as_ref()) else {
        return Ok(None);
    };
    let presigned = operator().presign_read(key, config.presign_expiry).await?;
    Ok(Some(presigned.uri().to_string()))
}

fn build_operator(config: &StorageConfig) -> AppResult<Operator> {
    match config {
        StorageConfig::Fs { root } => build_fs_operator(root),
        StorageConfig::S3 {
            bucket,
            region,
            endpoint,
            access_key_id,
            secret_access_key,
            prefix,
            path_style,
            ..
        } => build_s3_operator(
            bucket,
            region,
            endpoint.as_deref(),
            access_key_id.as_deref(),
            secret_access_key.as_deref(),
            prefix,
            *path_style,
        ),
    }
}

fn build_fs_operator(root: &str) -> AppResult<Operator> {
    let builder = opendal::services::Fs::default().root(root);
    let op = Operator::new(builder)?.layer(LoggingLayer::default());
    info!("Storage backend initialized: fs (root={})", root);
    Ok(op)
}

fn build_s3_operator(
    bucket: &str,
    region: &str,
    endpoint: Option<&str>,
    access_key_id: Option<&str>,
    secret_access_key: Option<&str>,
    prefix: &str,
    path_style: bool,
) -> AppResult<Operator> {
    let mut builder = opendal::services::S3::default()
        .bucket(bucket)
        .region(region);

    if let Some(endpoint) = endpoint {
        builder = builder.endpoint(endpoint);
    }
    if let Some(access_key_id) = access_key_id {
        builder = builder.access_key_id(access_key_id);
    }
    if let Some(secret_access_key) = secret_access_key {
        builder = builder.secret_access_key(secret_access_key);
    }
    if path_style {
        builder = builder.enable_virtual_host_style();
    }

    if !prefix.is_empty() {
        builder = builder.root(prefix);
    }

    let op = Operator::new(builder)?.layer(LoggingLayer::default());
    info!(
        "Storage backend initialized: s3 (bucket={}, region={}, endpoint={:?})",
        bucket, region, endpoint
    );
    Ok(op)
}

/// Build the storage key for a media file.
pub fn media_key(server_name: &str, media_id: &str) -> String {
    // A Matrix origin can include a port or an IPv6 literal. Windows
    // filesystems reject colons in directory components. Keep S3 keys
    // unchanged so the same bucket remains portable across hosts.
    #[cfg(windows)]
    if server_name.contains(':') && STORAGE.get().is_some_and(|storage| storage.filesystem) {
        return format!("media/{}/{media_id}", server_name.replace(':', "%3A"));
    }
    format!("media/{server_name}/{media_id}")
}

/// Build the storage key for a thumbnail file.
pub fn thumbnail_key(server_name: &str, media_id: &str, thumbnail_id: i64) -> String {
    format!(
        "{}.thumbnails/{thumbnail_id}",
        media_key(server_name, media_id)
    )
}

/// Write bytes to storage.
pub async fn write(key: &str, data: &[u8]) -> AppResult<()> {
    operator().write(key, data.to_vec()).await?;
    Ok(())
}

/// Read bytes from storage.
pub async fn read(key: &str) -> AppResult<Vec<u8>> {
    let data = operator().read(key).await?;
    Ok(data.to_vec())
}

/// Check if an object exists in storage.
pub async fn exists(key: &str) -> AppResult<bool> {
    Ok(operator().exists(key).await?)
}

/// Delete an object from storage.
pub async fn delete(key: &str) -> AppResult<()> {
    operator().delete(key).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn s3_presigns_media_reads_with_configured_credentials() {
        let storage = PreparedStorage::prepare(&StorageConfig::S3 {
            bucket: "test-bucket".into(),
            region: "us-east-1".into(),
            endpoint: Some("https://s3.example.invalid".into()),
            access_key_id: Some("test-access-key".into()),
            secret_access_key: Some("test-secret-key".into()),
            prefix: String::new(),
            path_style: false,
            redirect: true,
            presign_expiry: 300,
        })
        .unwrap();
        let request = storage
            .operator
            .presign_read(
                "media/example.org/foo",
                storage.redirect.unwrap().presign_expiry,
            )
            .await
            .unwrap();
        let query = request.uri().query().unwrap();
        assert!(query.contains("X-Amz-Algorithm=AWS4-HMAC-SHA256"));
        assert!(query.contains("X-Amz-Signature="));
    }
}
