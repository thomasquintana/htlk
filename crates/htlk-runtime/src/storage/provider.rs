//! Bounded single-request objects on qualified S3-compatible endpoints.
use super::{BlobError, BlobKey, BlobProvider, BlobSink, Creation, Durability, Transfer};
use aws_sdk_s3::{Client, error::SdkError};

/// An application-configured S3 client and bucket. The endpoint must implement
/// conditional creation, strong read-after-write and durable acknowledgments.
pub struct S3Blobs {
    client: Client,
    bucket: String,
    driver: Option<tokio::runtime::Handle>,
}

impl S3Blobs {
    /// Use the host's credentials, endpoint, retry policy and network timeouts.
    /// Construct inside the long-lived host runtime when sharing across
    /// execution workers. Keep its I/O driver running until the provider drains.
    /// Outside a runtime the caller supplies the driver on every poll.
    pub fn new(client: Client, bucket: String) -> Self {
        Self {
            client,
            bucket,
            driver: tokio::runtime::Handle::try_current().ok(),
        }
    }

    // Worker systems can disappear between any two decisions. Bind the SDK's
    // pooled sockets and background connection tasks to the host driver. Poll
    // inline to preserve the caller's cancellation and borrowed sink lifetime.
    fn transfer<'a, T>(
        &'a self,
        future: impl Future<Output = Result<T, BlobError>> + Send + 'a,
    ) -> Transfer<'a, T> {
        let mut task = Box::pin(future);
        Box::pin(std::future::poll_fn(move |cx| {
            let _guard = self.driver.as_ref().map(tokio::runtime::Handle::enter);
            task.as_mut().poll(cx)
        }))
    }
}

fn failure<E>(error: SdkError<E>) -> BlobError {
    if error
        .raw_response()
        .is_some_and(|response| response.status().as_u16() == 404)
    {
        BlobError::Missing
    } else {
        BlobError::Unavailable
    }
}

fn length(bytes: Option<i64>) -> Result<u64, BlobError> {
    bytes
        .and_then(|n| n.try_into().ok())
        .ok_or(BlobError::Corrupt)
}

fn candidate(page: &super::BlobPage, path: &str) -> Result<super::Digest, BlobError> {
    let (_, hex) = path.rsplit_once('/').ok_or(BlobError::Corrupt)?;
    let digest = format!("sha256:{hex}")
        .parse()
        .map_err(|_| BlobError::Corrupt)?;
    let key = BlobKey {
        namespace: page.lower.namespace.clone(),
        digest,
    };
    if path != key.path() {
        return Err(BlobError::Corrupt);
    }
    Ok(digest)
}

impl BlobProvider for S3Blobs {
    fn candidates<'a>(&'a self, page: &'a super::BlobPage) -> Transfer<'a, Vec<super::Digest>> {
        self.transfer(async move {
            let result = self
                .client
                .list_objects_v2()
                .bucket(&self.bucket)
                .prefix(format!("{}/objects/", page.namespace()))
                .set_start_after(page.after().map(BlobKey::path))
                .max_keys(i32::try_from(page.limit()).map_err(|_| BlobError::Invalid)?)
                .send()
                .await
                .map_err(failure)?;
            if result.is_truncated() == Some(true) && result.contents().len() != page.limit() {
                return Err(BlobError::Unavailable);
            }
            result
                .contents()
                .iter()
                .map(|row| candidate(page, row.key().ok_or(BlobError::Corrupt)?))
                .collect()
        })
    }

    fn durability(&self) -> Durability {
        Durability::Durable
    }

    fn create<'a>(&'a self, key: &'a BlobKey, bytes: Vec<u8>) -> Transfer<'a, Creation> {
        self.transfer(async move {
            let result = self
                .client
                .put_object()
                .bucket(&self.bucket)
                .key(key.path())
                .if_none_match("*")
                .body(bytes.into())
                .send()
                .await;
            match result {
                Ok(_) => Ok(Creation::Created),
                Err(error)
                    if error
                        .raw_response()
                        .is_some_and(|r| r.status().as_u16() == 412) =>
                {
                    Ok(Creation::Existing)
                },
                Err(_) => Err(BlobError::Unavailable),
            }
        })
    }

    fn length<'a>(&'a self, key: &'a BlobKey) -> Transfer<'a, u64> {
        self.transfer(async move {
            let meta = self
                .client
                .head_object()
                .bucket(&self.bucket)
                .key(key.path())
                .send()
                .await
                .map_err(failure)?;
            length(meta.content_length())
        })
    }

    fn read<'a>(&'a self, key: &'a BlobKey, sink: &'a mut BlobSink) -> Transfer<'a, ()> {
        self.transfer(async move {
            let mut object = self
                .client
                .get_object()
                .bucket(&self.bucket)
                .key(key.path())
                .send()
                .await
                .map_err(failure)?;
            let size = length(object.content_length())?;
            let start = sink.remaining();
            if size > start as u64 {
                return Err(BlobError::Limit);
            }
            while let Some(fragment) = object.body.next().await {
                sink.push(&fragment.map_err(|_| BlobError::Unavailable)?)?;
            }
            if start - sink.remaining() != size as usize {
                return Err(BlobError::Corrupt);
            }
            Ok(())
        })
    }

    fn remove<'a>(&'a self, key: &'a BlobKey) -> Transfer<'a, ()> {
        self.transfer(async move {
            self.client
                .delete_object()
                .bucket(&self.bucket)
                .key(key.path())
                .send()
                .await
                .map_err(failure)?;
            Ok(())
        })
    }
}
