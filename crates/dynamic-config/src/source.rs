use {
    anyhow::{Context, Result},
    configs::dynamic::Source,
    std::path::PathBuf,
};

/// A [`Source`] that is ready to be read.
pub(crate) enum Reader {
    File(PathBuf),
    #[cfg(feature = "s3")]
    S3 {
        reader: s3::Reader,
        key: String,
    },
}

impl Reader {
    pub(crate) async fn open(source: &Source) -> Result<Self> {
        match source {
            Source::File(path) => Ok(Self::File(path.clone())),
            #[cfg(feature = "s3")]
            Source::S3 { bucket, key } => Ok(Self::S3 {
                reader: s3::Reader::new(bucket.clone()).await,
                key: key.clone(),
            }),
            #[cfg(not(feature = "s3"))]
            Source::S3 { .. } => anyhow::bail!("this build cannot read overrides from S3"),
        }
    }

    /// The override as it is published now.
    pub(crate) async fn read(&self) -> Result<String> {
        match self {
            Self::File(path) => tokio::fs::read_to_string(path)
                .await
                .with_context(|| format!("could not read {}", path.display())),
            #[cfg(feature = "s3")]
            Self::S3 { reader, key } => String::from_utf8(reader.get(key).await?.into())
                .context("the override is not UTF-8"),
        }
    }
}
