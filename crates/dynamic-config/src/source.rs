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

    /// The override as it is published now, or `None` if none is published.
    pub(crate) async fn read(&self) -> Result<Option<String>> {
        match self {
            Self::File(path) => match tokio::fs::read_to_string(path).await {
                Ok(document) => Ok(Some(document)),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(err) => Err(err).with_context(|| format!("could not read {}", path.display())),
            },
            #[cfg(feature = "s3")]
            Self::S3 { reader, key } => reader
                .get(key)
                .await?
                .map(|object| String::from_utf8(object.into()).context("the override is not UTF-8"))
                .transpose(),
        }
    }
}
