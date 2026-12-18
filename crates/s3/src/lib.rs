//! Small abstraction over the AWS S3 SDK to upload arbitrary json object to S3
//! and to read objects from it.

use {
    anyhow::{Context, Result, anyhow},
    aws_sdk_s3::{
        Client,
        primitives::{ByteStream, SdkBody},
    },
    bytes::Bytes,
    flate2::{Compression, bufread, write},
    serde::Serialize,
    std::io::{Read, Write},
};

/// gzip level for every object archived to S3, so the eager and streaming
/// compression paths produce identical output.
const COMPRESSION_LEVEL: u32 = 3;

/// A streaming gzip sink: write plaintext in, then [`GzipWriter::finish`] for
/// the compressed bytes. Lets callers compress while streaming a payload
/// elsewhere, without materializing the full plaintext.
pub struct GzipWriter(write::GzEncoder<Vec<u8>>);

impl GzipWriter {
    pub fn new() -> Self {
        Self(write::GzEncoder::new(
            Vec::new(),
            Compression::new(COMPRESSION_LEVEL),
        ))
    }

    pub fn finish(self) -> std::io::Result<Vec<u8>> {
        self.0.finish()
    }
}

impl Default for GzipWriter {
    fn default() -> Self {
        Self::new()
    }
}

impl Write for GzipWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.0.flush()
    }
}

#[derive(Default)]
pub struct Config {
    pub bucket: String,
    /// Prepended to the the final filename for each uploaded object.
    pub filename_prefix: String,
}

#[derive(Debug, Clone)]
pub struct Uploader {
    bucket: String,
    filename_prefix: String,
    client: Client,
}

impl Uploader {
    pub async fn new(config: Config) -> Self {
        let uploader = Self {
            bucket: config.bucket,
            filename_prefix: config.filename_prefix,
            client: Client::new(&aws_config::from_env().load().await),
        };
        uploader.assert_credentials_are_usable().await;
        uploader
    }

    /// Upload the bytes json encoded to the configured S3 bucket. Returns the
    /// key under which the file can be queried
    pub async fn upload(
        &self,
        id: String,
        content: impl Serialize + Send + Sync + 'static,
    ) -> Result<String> {
        let bytes =
            tokio::task::spawn_blocking(move || serde_json::to_vec(&content).map(Bytes::from))
                .await
                .context("serialization task panicked")??;
        self.upload_json_bytes(id, bytes).await
    }

    /// Uploads bytes which are expected to be valid JSON to the configured S3
    /// bucket. Compresses the bytes before uploading. Returns the key under
    /// which the file can be queried.
    pub async fn upload_json_bytes(&self, id: String, content: Bytes) -> Result<String> {
        let compressed = tokio::task::spawn_blocking(move || Self::gzip(&content))
            .await
            .context("compression task panicked")??;
        self.upload_gzipped(id, Bytes::from(compressed)).await
    }

    /// Uploads bytes that are already gzip-compressed JSON, tagging the object
    /// with `Content-Encoding: gzip`.
    // NOTE: PUT's the whole gzipped blob, if the gzipped JSON is larger than
    // 5MB it might be worth it to consider multipart uploads as it's the
    // minimium S3 part size
    pub async fn upload_gzipped(&self, id: String, compressed: Bytes) -> Result<String> {
        let key = std::path::Path::new(&self.filename_prefix)
            .join(format!("{id}.json"))
            .to_str()
            .context(anyhow!("invalid path: {id}"))?
            .to_string();
        self.client
            .put_object()
            .bucket(self.bucket.clone())
            .key(key.clone())
            .body(ByteStream::new(SdkBody::from(compressed)))
            .content_encoding("gzip")
            .content_type("application/json")
            .send()
            .await?;
        Ok(key)
    }

    /// Uploads a small test file to verify that the credentials loaded from the
    /// environment allow uploads to S3.
    async fn assert_credentials_are_usable(&self) {
        const DOCS_URL: &str = "https://docs.rs/aws-config/latest/aws_config/default_provider/credentials/struct.DefaultCredentialsChain.html";
        self.upload(
            "test".into(),
            "test file to verify uploading capabilities".as_bytes(),
        )
        .await
        .unwrap_or_else(|err| {
            panic!(
                "Could not upload test file to S3.\n Either disable uploads to S3 by removing the \
                 s3_instance_upload_* arguments.\n Or make sure your environment variables are \
                 set up to contain the correct AWS credentials.\n See {DOCS_URL} for more details \
                 on that. \n{err:?}"
            )
        });
    }

    /// Compresses the input bytes using Gzip.
    fn gzip(bytes: &[u8]) -> Result<Vec<u8>> {
        let mut encoder = bufread::GzEncoder::new(bytes, Compression::new(COMPRESSION_LEVEL));
        let mut encoded: Vec<u8> = Vec::with_capacity(bytes.len());
        encoder.read_to_end(&mut encoded).context("gzip encoding")?;
        Ok(encoded)
    }
}

/// Reads objects from one S3 bucket, with the credentials of the environment.
#[derive(Debug, Clone)]
pub struct Reader {
    bucket: String,
    client: Client,
}

impl Reader {
    pub async fn new(bucket: String) -> Self {
        Self {
            bucket,
            client: Client::new(&aws_config::from_env().load().await),
        }
    }

    /// The content of the object stored under `key`, or `None` if the bucket
    /// has no such object.
    pub async fn get(&self, key: &str) -> Result<Option<Bytes>> {
        let request = self.client.get_object().bucket(&self.bucket).key(key);
        let object = match request.send().await {
            Ok(object) => object,
            Err(err)
                if err
                    .as_service_error()
                    .is_some_and(|err| err.is_no_such_key()) =>
            {
                return Ok(None);
            }
            Err(err) => {
                return Err(err)
                    .with_context(|| format!("could not get s3://{}/{key}", self.bucket));
            }
        };
        let body = object
            .body
            .collect()
            .await
            .with_context(|| format!("could not read s3://{}/{key}", self.bucket))?;
        Ok(Some(body.into_bytes()))
    }
}

#[cfg(test)]
mod tests {
    use {super::*, flate2::read::GzDecoder, serde_json::json};

    // This test requires AWS credentials to be set via env variables.
    // See https://docs.rs/aws-config/latest/aws_config/default_provider/credentials/struct.DefaultCredentialsChain.html
    // to know which arguments are expected and in what precedence they
    // get loaded.
    #[tokio::test]
    #[ignore]
    async fn real_upload() {
        let config = Config {
            bucket: std::env::var("BUCKET").unwrap(),
            filename_prefix: "test/".to_string(),
        };

        // Upload a reasonable amount of data. This helps see the benefits of
        // compression.
        let value = serde_json::to_string(&json!({
            "content": include_str!("../../../README.md"),
            "timestamp": chrono::Utc::now().to_string(),
        }))
        .unwrap();

        let uploader = Uploader::new(config).await;
        let key = uploader
            .upload("test".to_string(), value.clone().into_bytes())
            .await
            .unwrap();

        let get_object = uploader
            .client
            .get_object()
            .bucket(uploader.bucket)
            .key(key)
            .send()
            .await
            .unwrap();
        let body = get_object.body.collect().await.unwrap().to_vec();

        let mut decoder = GzDecoder::new(body.as_slice());
        let mut decoded = String::new();
        decoder.read_to_string(&mut decoded).unwrap();

        assert_eq!(value, decoded);
    }
}
