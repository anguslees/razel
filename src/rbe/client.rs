//! A client for the [Remote Execution API]: the capabilities, content-addressable storage (CAS),
//! ByteStream, action cache, and execution services of a remote cache or RBE service.
//!
//! [Remote Execution API]: https://github.com/bazelbuild/remote-apis

use super::digest::{self, Hasher, PREFERRED, SUPPORTED};
use crate::bazel::package::{Digest, DigestFunction};
use bazel_remote_apis::build::bazel::remote::execution::v2 as reapi;
use bazel_remote_apis::google::bytestream::{self, byte_stream_client::ByteStreamClient};
use bazel_remote_apis::google::longrunning::{Operation, operation};
use bazel_remote_apis::google::rpc;
use bytes::{Bytes, BytesMut};
use futures::FutureExt;
use futures::future::BoxFuture;
use futures::stream::{self, BoxStream, Stream, StreamExt, TryStreamExt};
use prost::Message;
use reapi::action_cache_client::ActionCacheClient;
use reapi::capabilities_client::CapabilitiesClient;
use reapi::content_addressable_storage_client::ContentAddressableStorageClient;
use reapi::execution_client::ExecutionClient;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::{OnceCell, Semaphore, SemaphorePermit};
use tonic::metadata::MetadataValue;
use tonic::transport::{Channel, ClientTlsConfig, Endpoint};
use tonic::{Code, Status};

/// The largest message that razel sends or receives: the default limit of gRPC's servers and of
/// tonic's clients on the messages they receive.
const MAX_MESSAGE_SIZE: usize = 4 * 1024 * 1024;

/// The limit on the size of a batch request or response, when the server sets none. Razel also
/// keeps to it when the server allows more, since that's as large a message as it accepts.
const DEFAULT_MAX_BATCH_TOTAL_SIZE: usize = MAX_MESSAGE_SIZE;

/// How many `FindMissingBlobs` requests [`RemoteClient::find_missing_blobs`] makes at once, when it
/// has more digests than fit in one.
const MAX_CONCURRENT_LOOKUPS: usize = CONNECTIONS;

// Throughput to a distant service is at most the data in flight (sent, but not yet acknowledged)
// per round trip, so reaching 10 Gbit/s over a 200 ms round trip takes 250 MB in flight. These
// limit what razel can have in flight:
//
// * HTTP/2 flow control. A receiver advertises how much it will buffer, per connection and per
//   stream (request), and the sender waits for it to read data before sending more. For downloads,
//   razel advertises CONNECTION_WINDOW and STREAM_WINDOW. For uploads, the service advertises its
//   own: grpc-go's servers start at 64 KiB and grow theirs to 16 MiB as they measure the connection,
//   and hyper's servers, such as NativeLink by default, advertise 1 MiB.
// * TCP. The kernel's socket buffers limit each connection: by default, to 4 MiB each way on macOS,
//   and on Linux to 4 MiB for sending and 6 MiB or more for receiving.
// * gRPC. One request is one HTTP/2 stream, which has only its stream window in flight, and the
//   requests on one connection share its window. Messages are sent one after another without
//   waiting for replies, so their size doesn't limit what is in flight.
//
// So the client spreads requests over CONNECTIONS connections, makes many requests at once, and
// reads each large blob in parts, at once.

/// How many connections a client makes to its service, each when it first needs it. Requests take
/// turns between them.
const CONNECTIONS: usize = 16;

/// How much the service may send on one connection before razel reads it. This also limits the
/// memory that data razel hasn't read yet can take, to this much per connection. Over all the
/// connections, it's enough for 10 Gbit/s over 200 ms.
const CONNECTION_WINDOW: u32 = 16 * 1024 * 1024;

/// How much the service may send in one response before razel reads it. This is less than the
/// connection's window, so that a response that razel reads slowly doesn't stall the others on its
/// connection.
const STREAM_WINDOW: u32 = 4 * 1024 * 1024;

/// Blobs larger than this are read in parts of this size, several at once, since one response can
/// only have [`STREAM_WINDOW`] in flight. The service can send a part this size without waiting for
/// razel to read it.
const READ_PART_SIZE: u64 = STREAM_WINDOW as u64;

/// How many parts of one blob razel reads at once: enough to fill the windows of all the
/// connections. This also limits how far a stream of a blob reads ahead of its reader, to this many
/// parts (256 MiB).
const MAX_CONCURRENT_READ_PARTS: usize = CONNECTIONS * (CONNECTION_WINDOW / STREAM_WINDOW) as usize;

/// How many bytes of a blob each ByteStream write request carries. Larger messages take less work
/// per byte to send. This is well within the 4 MiB that gRPC servers accept by default.
const WRITE_CHUNK_SIZE: usize = 1024 * 1024;

/// How many batch or ByteStream uploads [`RemoteClient::upload_blobs`] makes at once.
///
/// Each takes at least a round trip, so this limits uploads of many blobs to this many per round
/// trip. Servers may also limit the batches they accept to as little as 64 KiB (NativeLink does),
/// leaving ByteStream writes, one per blob, for anything larger. So this is high, as Bazel's
/// defaults are (100 requests on each of up to 100 connections), though within the 100 or more
/// requests that servers usually allow at once on each connection. [`MAX_UPLOAD_BYTES_IN_FLIGHT`]
/// limits the memory that they take.
const MAX_CONCURRENT_UPLOADS: usize = 64 * CONNECTIONS;

/// How much of the data of a client's uploads may be in flight at once: enough for 10 Gbit/s over
/// 200 ms.
///
/// The generated request messages own their data, so an upload copies what it sends into them,
/// and gRPC copies each message again as it encodes it, keeping the encoded copy until HTTP/2 sends
/// it. A batch therefore holds a copy of all its blobs until the server accepts them, and a
/// ByteStream write holds copies of up to two of its messages. Without a limit, 1024 uploads of
/// 4 MiB batches would hold 4 GiB of copies, besides the blobs themselves.
const MAX_UPLOAD_BYTES_IN_FLIGHT: usize = 256 * 1024 * 1024;

/// The gRPC metadata key under which REAPI clients describe themselves and their requests.
const REQUEST_METADATA_KEY: &str = "build.bazel.remote.execution.v2.requestmetadata-bin";

/// The type of an `ExecuteResponse` packed in an `Operation`.
const EXECUTE_RESPONSE_TYPE_NAME: &str = "build.bazel.remote.execution.v2.ExecuteResponse";

/// A connection to one instance of a Remote Execution API service.
///
/// The client uses one digest function for all its digests, which it chooses from those the
/// server supports when it first needs one: see [`RemoteClient::digest_function`].
///
/// Cloning a client is cheap: clones share their connections, and what they learn of the server's
/// capabilities.
#[derive(Clone, Debug)]
pub(crate) struct RemoteClient {
    /// Connections to the service, which requests take turns between.
    channels: Arc<[Channel]>,
    next_channel: Arc<AtomicUsize>,
    instance_name: Arc<str>,
    /// The digest function to use, as `--digest_function` gives, or `None` for the client to
    /// choose one.
    requested_digest_function: Option<DigestFunction>,
    capabilities: Arc<OnceCell<reapi::ServerCapabilities>>,
    digest_function: Arc<OnceCell<DigestFunction>>,
    request_metadata: MetadataValue<tonic::metadata::Binary>,
    /// Limits the data of the uploads in flight, over all the client's clones.
    upload_budget: Arc<Budget>,
}

/// A number of bytes, which tasks take shares of and give back.
#[derive(Debug)]
struct Budget {
    available: Semaphore,
    total: u32,
}

impl Budget {
    fn new(total: usize) -> Self {
        let total = u32::try_from(total).expect("budgets are less than 4 GiB");
        Self {
            available: Semaphore::new(total as usize),
            total,
        }
    }

    /// Waits for `bytes` of the budget, which are given back when the permit is dropped. A share
    /// larger than the whole budget takes the whole budget, so it waits for the others to finish
    /// rather than forever.
    async fn take(&self, bytes: usize) -> SemaphorePermit<'_> {
        let bytes = u32::try_from(bytes).unwrap_or(u32::MAX).min(self.total);
        self.available
            .acquire_many(bytes)
            .await
            .expect("budgets are never closed")
    }
}

impl RemoteClient {
    /// A client of `instance_name` over `channels`, which are connections to the same service.
    pub(crate) fn new(
        channels: impl IntoIterator<Item = Channel>,
        instance_name: impl Into<Arc<str>>,
    ) -> Self {
        let channels: Arc<[Channel]> = channels.into_iter().collect();
        assert!(!channels.is_empty(), "a client needs a connection");
        let request_metadata = reapi::RequestMetadata {
            tool_details: Some(reapi::ToolDetails {
                tool_name: "razel".to_owned(),
                tool_version: env!("CARGO_PKG_VERSION").to_owned(),
            }),
            ..Default::default()
        };
        Self {
            channels,
            next_channel: Arc::default(),
            instance_name: instance_name.into(),
            requested_digest_function: None,
            capabilities: Arc::default(),
            digest_function: Arc::default(),
            request_metadata: MetadataValue::from_bytes(&request_metadata.encode_to_vec()),
            upload_budget: Arc::new(Budget::new(MAX_UPLOAD_BYTES_IN_FLIGHT)),
        }
    }

    /// This client, but using `function` for its digests, as `--digest_function` asks, rather
    /// than choosing a function. It fails to make requests if the server doesn't support
    /// `function`.
    pub(crate) fn with_digest_function(self, function: DigestFunction) -> Self {
        Self {
            requested_digest_function: Some(function),
            digest_function: Arc::default(),
            ..self
        }
    }

    /// This client, but with its own budget of `bytes` for the data of uploads in flight.
    #[cfg(test)]
    fn with_upload_budget(self, bytes: usize) -> Self {
        Self {
            upload_budget: Arc::new(Budget::new(bytes)),
            ..self
        }
    }

    /// A client of `instance_name` at `target`, which is a URI like Bazel's `--remote_executor`
    /// and `--remote_cache` take: `grpc://host:port` for plaintext, or `grpcs://host:port` or just
    /// `host:port` for TLS.
    ///
    /// This doesn't connect yet: the client makes each of its [`CONNECTIONS`] connections when it
    /// first uses it, so commands that don't use the service don't wait for it. It must be called
    /// in a Tokio runtime, and the client only works while that runtime runs.
    pub(crate) fn connect_lazy(
        target: &str,
        instance_name: impl Into<Arc<str>>,
    ) -> anyhow::Result<Self> {
        let endpoint = endpoint(target)?;
        let channels = (0..CONNECTIONS).map(|_| endpoint.connect_lazy());
        Ok(Self::new(channels, instance_name))
    }

    pub(crate) fn instance_name(&self) -> &str {
        &self.instance_name
    }

    /// The digest function of this client's digests, which is chosen once per client and its
    /// clones, from the functions that the server supports.
    ///
    /// REAPI has no negotiation beyond that: the server lists the functions it supports in its
    /// capabilities, and each request names the one the client chose. If the client was given a
    /// function with [`RemoteClient::with_digest_function`], it checks that the server supports it,
    /// as Bazel does. Otherwise it chooses the first of [`PREFERRED`] that the server supports:
    /// BLAKE3, or SHA-256 like Bazel.
    pub(crate) async fn digest_function(&self) -> Result<DigestFunction, Status> {
        self.digest_function
            .get_or_try_init(|| async {
                choose_digest_function(self.capabilities().await?, self.requested_digest_function)
            })
            .await
            .copied()
    }

    /// The digest of `data`, under this client's digest function.
    pub(crate) async fn digest_of(&self, data: &[u8]) -> Result<Digest, Status> {
        let function = self.digest_function().await?;
        digest::digest_of(function, data).map_err(|error| Status::unimplemented(error.to_string()))
    }

    /// The capabilities of the server, which are fetched once per client and its clones.
    pub(crate) async fn capabilities(&self) -> Result<&reapi::ServerCapabilities, Status> {
        self.capabilities
            .get_or_try_init(|| async {
                let request = reapi::GetCapabilitiesRequest {
                    instance_name: self.instance_name.to_string(),
                };
                let response = CapabilitiesClient::new(self.channel())
                    .get_capabilities(self.request(request))
                    .await?;
                Ok(response.into_inner())
            })
            .await
    }

    /// The largest batch request or response, encoded.
    ///
    /// REAPI limits the total size of a batch's blobs to the server's `max_batch_total_size_bytes`,
    /// but servers such as Buildbarn set it to their limit on the size of a message, which holds
    /// more than the blobs. So razel keeps whole messages within it.
    async fn max_batch_total_size(&self) -> Result<usize, Status> {
        let server_limit = self
            .capabilities()
            .await?
            .cache_capabilities
            .as_ref()
            .map_or(0, |capabilities| capabilities.max_batch_total_size_bytes);
        Ok(match usize::try_from(server_limit) {
            Ok(limit) if limit > 0 => limit.min(DEFAULT_MAX_BATCH_TOTAL_SIZE),
            _ => DEFAULT_MAX_BATCH_TOTAL_SIZE,
        })
    }

    /// Which of `digests` the CAS doesn't have, in the order given.
    ///
    /// The digests are split between as many requests as it takes to keep each within
    /// [`MAX_MESSAGE_SIZE`]. The response to a request lists at most the digests of the request,
    /// encoded the same way, so it fits too, even if all of them are missing. Responses needn't
    /// list digests in the order of their requests, so each request's digests are filtered by
    /// its response.
    pub(crate) async fn find_missing_blobs(
        &self,
        digests: impl IntoIterator<Item = Digest>,
    ) -> Result<Vec<Digest>, Status> {
        let empty_request = reapi::FindMissingBlobsRequest {
            instance_name: self.instance_name.to_string(),
            blob_digests: Vec::new(),
            digest_function: self.digest_function().await?.into(),
        };
        // As in `upload_blobs`, the lookups own clones of the client, and are made before waiting.
        let mut requests: Vec<BoxFuture<'static, Result<Vec<Digest>, Status>>> = Vec::new();
        for blob_digests in lookups(digests, empty_request.encoded_len(), MAX_MESSAGE_SIZE) {
            let request = reapi::FindMissingBlobsRequest {
                blob_digests: blob_digests.clone(),
                ..empty_request.clone()
            };
            let client = self.clone();
            requests.push(
                async move {
                    let request = client.request(request);
                    let response = client.cas().find_missing_blobs(request).await?;
                    let missing = response.into_inner().missing_blob_digests;
                    Ok(in_order(blob_digests, missing))
                }
                .boxed(),
            );
        }
        let responses = stream::iter(requests)
            .buffered(MAX_CONCURRENT_LOOKUPS)
            .try_collect::<Vec<_>>()
            .await?;
        Ok(responses.concat())
    }

    /// Reads a blob from the CAS, checking that its contents match its digest.
    pub(crate) async fn read_blob(&self, digest: &Digest) -> Result<Bytes, Status> {
        let mut chunks = self.read_blob_stream(digest).await?;
        // The size comes from remote metadata, such as a directory's node, which may be wrong, so
        // only allocate for it once the CAS has sent some of the blob, and then fallibly.
        let mut contents = buffer_for(digest)?;
        while let Some(chunk) = chunks.try_next().await? {
            // The stream ends with an error rather than send more than the digest's size.
            contents.extend_from_slice(&chunk);
        }
        Ok(Bytes::from(contents))
    }

    /// Streams a blob from the CAS with ByteStream.
    ///
    /// A blob of up to [`READ_PART_SIZE`] is streamed as the server sends it. A larger blob is read
    /// in parts of that size, up to [`MAX_CONCURRENT_READ_PARTS`] at once, and streamed a part at a
    /// time, in order. Reading stops when the stream isn't read, after the service has sent what
    /// its windows allow.
    ///
    /// This returns once the first of the contents arrive, so an error such as the blob being
    /// missing is returned here, rather than from the stream. The stream checks that the contents
    /// match the digest, and ends with an error if they don't.
    pub(crate) async fn read_blob_stream(
        &self,
        digest: &Digest,
    ) -> Result<BoxStream<'static, Result<Bytes, Status>>, Status> {
        let function = self.digest_function().await?;
        let mut verifier = Verifier::new(function, digest)?;
        let size = verifier.expected_size;
        if size == 0 {
            // Servers needn't store the empty blob, so don't ask for it.
            verifier.finish()?;
            return Ok(stream::empty().boxed());
        }
        let resource_name = self.blob_resource_name(function, digest);
        if size <= READ_PART_SIZE {
            let mut responses = self.read_responses(resource_name, 0, 0).await?;
            // Servers may only report errors after their response starts.
            let first = responses.message().await?;
            return Ok(async_stream::try_stream! {
                let mut next = first;
                while let Some(response) = next {
                    verifier.update(&response.data)?;
                    yield Bytes::from(response.data);
                    next = responses.message().await?;
                }
                verifier.finish()?;
            }
            .boxed());
        }

        let client = self.clone();
        let parts = (0..size)
            .step_by(READ_PART_SIZE as usize)
            .map(move |offset| {
                let limit = READ_PART_SIZE.min(size - offset);
                client
                    .clone()
                    .read_part(resource_name.clone(), offset, limit)
            });
        let mut parts = stream::iter(parts).buffered(MAX_CONCURRENT_READ_PARTS);
        let first = parts.try_next().await?;
        Ok(async_stream::try_stream! {
            let mut next = first;
            while let Some(part) = next {
                verifier.update(&part)?;
                yield part;
                next = parts.try_next().await?;
            }
            verifier.finish()?;
        }
        .boxed())
    }

    /// The responses to a ByteStream read of `limit` bytes of a blob from `offset`, or of the rest
    /// of it if `limit` is 0.
    async fn read_responses(
        &self,
        resource_name: String,
        offset: u64,
        limit: u64,
    ) -> Result<tonic::Streaming<bytestream::ReadResponse>, Status> {
        let request = bytestream::ReadRequest {
            resource_name,
            read_offset: offset as i64,
            read_limit: limit as i64,
        };
        Ok(self
            .byte_stream()
            .read(self.request(request))
            .await?
            .into_inner())
    }

    /// Reads `limit` bytes of a blob from `offset`, which the blob must have.
    async fn read_part(
        self,
        resource_name: String,
        offset: u64,
        limit: u64,
    ) -> Result<Bytes, Status> {
        let responses = self.read_responses(resource_name, offset, limit).await?;
        collect_part(responses.map_ok(|response| response.data), offset, limit).await
    }

    /// Reads blobs from the CAS in one request, which must fit in a batch. Unlike the other reads,
    /// this doesn't check that contents match digests.
    pub(crate) async fn batch_read_blobs(
        &self,
        digests: impl IntoIterator<Item = Digest>,
    ) -> Result<Vec<(Digest, Result<Bytes, Status>)>, Status> {
        let request = reapi::BatchReadBlobsRequest {
            instance_name: self.instance_name.to_string(),
            digests: digests.into_iter().collect(),
            digest_function: self.digest_function().await?.into(),
            ..Default::default()
        };
        let response = self.cas().batch_read_blobs(self.request(request)).await?;
        response
            .into_inner()
            .responses
            .into_iter()
            .map(|response| {
                let digest = response
                    .digest
                    .ok_or_else(|| Status::internal("BatchReadBlobs response has no digest"))?;
                let result = match response.status {
                    Some(status) if status.code != Code::Ok as i32 => Err(rpc_status(status)),
                    _ => Ok(Bytes::from(response.data)),
                };
                Ok((digest, result))
            })
            .collect()
    }

    /// Writes blobs to the CAS in one request, which must fit in a batch.
    pub(crate) async fn batch_update_blobs(
        &self,
        blobs: impl IntoIterator<Item = (Digest, Bytes)>,
    ) -> Result<(), Status> {
        let blobs = blobs.into_iter().collect::<Vec<_>>();
        // The request holds a copy of every blob until the server responds.
        let size = blobs.iter().map(|(_, data)| data.len()).sum();
        let _budget = self.upload_budget.take(size).await;
        let request = reapi::BatchUpdateBlobsRequest {
            instance_name: self.instance_name.to_string(),
            requests: blobs
                .into_iter()
                .map(
                    |(digest, data)| reapi::batch_update_blobs_request::Request {
                        digest: Some(digest),
                        data: data.into(),
                        ..Default::default()
                    },
                )
                .collect(),
            digest_function: self.digest_function().await?.into(),
        };
        let response = self.cas().batch_update_blobs(self.request(request)).await?;
        for response in response.into_inner().responses {
            if let Some(status) = response.status
                && status.code != Code::Ok as i32
            {
                let digest = response.digest.unwrap_or_default();
                let status = rpc_status(status);
                return Err(Status::new(
                    status.code(),
                    format!(
                        "failed to upload blob {}: {}",
                        digest::display(&digest),
                        status.message()
                    ),
                ));
            }
        }
        Ok(())
    }

    /// Writes one blob, of any size, to the CAS with ByteStream.
    pub(crate) async fn write_blob(&self, digest: &Digest, data: Bytes) -> Result<(), Status> {
        if u64::try_from(digest.size_bytes) != Ok(data.len() as u64) {
            return Err(Status::invalid_argument(format!(
                "blob {} has {} bytes",
                digest::display(digest),
                data.len()
            )));
        }
        let resource_name = self.upload_resource_name(self.digest_function().await?, digest);
        // The write holds copies of up to two of its messages at once: one that it encodes, and
        // one that waits for HTTP/2 to send it.
        let _budget = self
            .upload_budget
            .take(data.len().min(2 * WRITE_CHUNK_SIZE))
            .await;
        let chunks = data.len().div_ceil(WRITE_CHUNK_SIZE).max(1);
        let requests = stream::iter((0..chunks).map(move |index| {
            let start = index * WRITE_CHUNK_SIZE;
            let end = (start + WRITE_CHUNK_SIZE).min(data.len());
            bytestream::WriteRequest {
                // Only the first request needs to name the resource.
                resource_name: if index == 0 {
                    resource_name.clone()
                } else {
                    String::new()
                },
                write_offset: start as i64,
                finish_write: index + 1 == chunks,
                data: data.slice(start..end).into(),
            }
        }));
        match self.byte_stream().write(self.request(requests)).await {
            // A server that already has the blob may say so before all of it is sent, by
            // returning its full size or `ALREADY_EXISTS`.
            Ok(response) if response.get_ref().committed_size == digest.size_bytes => Ok(()),
            Ok(response) => Err(Status::data_loss(format!(
                "server committed {} of the {} bytes of blob {}",
                response.get_ref().committed_size,
                digest.size_bytes,
                digest::display(digest)
            ))),
            Err(status) if status.code() == Code::AlreadyExists => Ok(()),
            Err(status) => Err(status),
        }
    }

    /// Uploads whichever of `blobs` the CAS doesn't already have: in batches where they fit, and
    /// with ByteStream where they don't.
    pub(crate) async fn upload_blobs(
        &self,
        blobs: impl IntoIterator<Item = (Digest, Bytes)>,
    ) -> Result<(), Status> {
        // Servers needn't store the empty blob.
        let blobs: HashMap<Digest, Bytes> = blobs
            .into_iter()
            .filter(|(digest, _)| digest.size_bytes != 0)
            .collect();
        if blobs.is_empty() {
            return Ok(());
        }
        let missing = self.find_missing_blobs(blobs.keys().cloned()).await?;
        let empty_request = reapi::BatchUpdateBlobsRequest {
            instance_name: self.instance_name.to_string(),
            requests: Vec::new(),
            digest_function: self.digest_function().await?.into(),
        };
        let limit = self.max_batch_total_size().await?;
        let missing = missing.into_iter().filter_map(|digest| {
            let data = blobs.get(&digest)?.clone();
            Some((digest, data))
        });
        let (batches, streamed) = batches(missing, empty_request.encoded_len(), limit);

        // Each upload owns a clone of the client, and they're made before waiting for any, so
        // that the future of `upload_blobs` holds no closure that borrows across an `.await`. The
        // compiler can't prove such a future `Send` for all lifetimes, as `tokio::spawn` needs.
        let mut uploads: Vec<BoxFuture<'static, Result<(), Status>>> = Vec::new();
        for batch in batches {
            let client = self.clone();
            uploads.push(async move { client.batch_update_blobs(batch).await }.boxed());
        }
        for (digest, data) in streamed {
            let client = self.clone();
            uploads.push(async move { client.write_blob(&digest, data).await }.boxed());
        }
        stream::iter(uploads)
            .buffer_unordered(MAX_CONCURRENT_UPLOADS)
            .try_collect()
            .await
    }

    /// The action cache's result for an action, or `None` if it has none.
    pub(crate) async fn get_action_result(
        &self,
        action_digest: &Digest,
    ) -> Result<Option<reapi::ActionResult>, Status> {
        let request = reapi::GetActionResultRequest {
            instance_name: self.instance_name.to_string(),
            action_digest: Some(action_digest.clone()),
            digest_function: self.digest_function().await?.into(),
            ..Default::default()
        };
        match ActionCacheClient::new(self.channel())
            .get_action_result(self.request(request))
            .await
        {
            Ok(response) => Ok(Some(response.into_inner())),
            Err(status) if status.code() == Code::NotFound => Ok(None),
            Err(status) => Err(status),
        }
    }

    /// Stores the result of an action in the action cache, returning what the cache stored.
    pub(crate) async fn update_action_result(
        &self,
        action_digest: &Digest,
        action_result: reapi::ActionResult,
    ) -> Result<reapi::ActionResult, Status> {
        let request = reapi::UpdateActionResultRequest {
            instance_name: self.instance_name.to_string(),
            action_digest: Some(action_digest.clone()),
            action_result: Some(action_result),
            digest_function: self.digest_function().await?.into(),
            ..Default::default()
        };
        let response = ActionCacheClient::new(self.channel())
            .update_action_result(self.request(request))
            .await?;
        Ok(response.into_inner())
    }

    /// Executes an action, whose `Action` message and inputs must already be in the CAS, and waits
    /// for it to finish.
    ///
    /// This fails if the service fails to run the action, but not if the action itself fails: then
    /// the response's result has the action's nonzero exit code.
    pub(crate) async fn execute(
        &self,
        action_digest: &Digest,
        skip_cache_lookup: bool,
    ) -> Result<reapi::ExecuteResponse, Status> {
        // Waiting for the operation uses the same connection, as a load balancer may route
        // connections to different servers.
        let mut client = ExecutionClient::new(self.channel());
        let request = reapi::ExecuteRequest {
            instance_name: self.instance_name.to_string(),
            skip_cache_lookup,
            action_digest: Some(action_digest.clone()),
            digest_function: self.digest_function().await?.into(),
            ..Default::default()
        };
        let mut operations = client.execute(self.request(request)).await?.into_inner();
        let mut operation_name = None;
        loop {
            let mut updated = false;
            while let Some(operation) = operations.message().await? {
                if operation.done {
                    return execute_response(operation);
                }
                updated = true;
                operation_name = Some(operation.name);
            }
            // The stream ended before the operation did, as servers may do, so wait for it again.
            let name = match &operation_name {
                Some(name) if updated => name.clone(),
                _ => {
                    return Err(Status::unavailable(
                        "execution stream ended without updating its operation",
                    ));
                }
            };
            let request = reapi::WaitExecutionRequest { name };
            operations = client
                .wait_execution(self.request(request))
                .await?
                .into_inner();
        }
    }

    /// The connection for the next request.
    fn channel(&self) -> Channel {
        let next = self.next_channel.fetch_add(1, Ordering::Relaxed);
        self.channels[next % self.channels.len()].clone()
    }

    fn cas(&self) -> ContentAddressableStorageClient<Channel> {
        ContentAddressableStorageClient::new(self.channel())
    }

    fn byte_stream(&self) -> ByteStreamClient<Channel> {
        ByteStreamClient::new(self.channel())
    }

    /// A request carrying `message`, and metadata that describes razel to the server.
    fn request<T>(&self, message: T) -> tonic::Request<T> {
        let mut request = tonic::Request::new(message);
        request
            .metadata_mut()
            .insert_bin(REQUEST_METADATA_KEY, self.request_metadata.clone());
        request
    }

    /// The ByteStream resource name that reads a blob:
    /// `{instance_name}/blobs/{digest_function/}{hash}/{size}`.
    fn blob_resource_name(&self, function: DigestFunction, digest: &Digest) -> String {
        let mut name = self.resource_name_prefix();
        push_blob_path(&mut name, function, digest);
        name
    }

    /// A ByteStream resource name that writes a blob:
    /// `{instance_name}/uploads/{uuid}/blobs/{digest_function/}{hash}/{size}`.
    fn upload_resource_name(&self, function: DigestFunction, digest: &Digest) -> String {
        let mut name = self.resource_name_prefix();
        name.push_str("uploads/");
        name.push_str(&uuid::Uuid::new_v4().to_string());
        name.push('/');
        push_blob_path(&mut name, function, digest);
        name
    }

    fn resource_name_prefix(&self) -> String {
        if self.instance_name.is_empty() {
            String::new()
        } else {
            format!("{}/", self.instance_name)
        }
    }
}

/// Those of `requested` that are in `missing`, in the order of `requested`. Digests in `missing`
/// that weren't requested are left out.
fn in_order(requested: Vec<Digest>, missing: Vec<Digest>) -> Vec<Digest> {
    let missing = missing.into_iter().collect::<HashSet<_>>();
    requested
        .into_iter()
        .filter(|digest| missing.contains(digest))
        .collect()
}

/// The `limit` bytes from `offset` of a blob, from the contents of the responses to a ranged
/// ByteStream read of them, which must be exactly that many bytes, and end without an error.
async fn collect_part(
    contents: impl Stream<Item = Result<Vec<u8>, Status>>,
    offset: u64,
    limit: u64,
) -> Result<Bytes, Status> {
    let mut contents = std::pin::pin!(contents);
    // A part is at most `READ_PART_SIZE`, so this allocation is small.
    let mut part = BytesMut::with_capacity(limit as usize);
    while let Some(data) = contents.try_next().await? {
        if (part.len() + data.len()) as u64 > limit {
            return Err(Status::data_loss(format!(
                "server sent more than the {limit} bytes from offset {offset} of a blob"
            )));
        }
        part.extend_from_slice(&data);
    }
    if part.len() as u64 != limit {
        return Err(Status::data_loss(format!(
            "server sent {} of the {limit} bytes from offset {offset} of a blob",
            part.len()
        )));
    }
    Ok(part.freeze())
}

/// An empty buffer that can take the contents of the blob with `digest` without growing, or
/// `RESOURCE_EXHAUSTED` if razel can't allocate one.
fn buffer_for(digest: &Digest) -> Result<Vec<u8>, Status> {
    let too_large = || {
        Status::resource_exhausted(format!(
            "blob {} is too large to read into memory",
            digest::display(digest)
        ))
    };
    let size = usize::try_from(digest.size_bytes).map_err(|_| too_large())?;
    let mut buffer = Vec::new();
    buffer.try_reserve_exact(size).map_err(|_| too_large())?;
    Ok(buffer)
}

/// Splits `blobs` into the batches of `BatchUpdateBlobs` requests that each encode to at most
/// `limit` bytes, given that a request without blobs encodes to `overhead` bytes, and the blobs
/// that don't fit in a request alone, for ByteStream.
#[allow(clippy::type_complexity)]
fn batches(
    blobs: impl IntoIterator<Item = (Digest, Bytes)>,
    overhead: usize,
    limit: usize,
) -> (Vec<Vec<(Digest, Bytes)>>, Vec<(Digest, Bytes)>) {
    use prost::encoding::{encoded_len_varint, key_len, message};

    let mut batches = Vec::new();
    let mut streamed = Vec::new();
    let mut batch = Vec::new();
    let mut size = overhead;
    for (digest, data) in blobs {
        // The encoded size of the blob's entry in field 2, `requests`, of the request: a
        // `Request` of its digest (field 1) and its data (field 2), which is never empty.
        let entry = message::encoded_len(1, &digest)
            + key_len(2)
            + encoded_len_varint(data.len() as u64)
            + data.len();
        let entry = key_len(2) + encoded_len_varint(entry as u64) + entry;
        if overhead + entry > limit {
            streamed.push((digest, data));
            continue;
        }
        if size + entry > limit {
            batches.push(std::mem::take(&mut batch));
            size = overhead;
        }
        size += entry;
        batch.push((digest, data));
    }
    if !batch.is_empty() {
        batches.push(batch);
    }
    (batches, streamed)
}

/// Splits `digests` into the lists of digests of requests that each encode to at most `limit`
/// bytes, given that a request without digests encodes to `overhead` bytes. A digest that doesn't
/// fit in a request alone gets a request of its own, which the server may reject.
fn lookups(
    digests: impl IntoIterator<Item = Digest>,
    overhead: usize,
    limit: usize,
) -> Vec<Vec<Digest>> {
    // `blob_digests` and `missing_blob_digests` are both field 2 of their messages.
    const FIELD: u32 = 2;
    let mut lookups = Vec::new();
    let mut lookup = Vec::new();
    let mut size = overhead;
    for digest in digests {
        let digest_size = prost::encoding::message::encoded_len(FIELD, &digest);
        if !lookup.is_empty() && size + digest_size > limit {
            lookups.push(std::mem::take(&mut lookup));
            size = overhead;
        }
        size += digest_size;
        lookup.push(digest);
    }
    if !lookup.is_empty() {
        lookups.push(lookup);
    }
    lookups
}

/// Appends `blobs/{digest_function/}{hash}/{size}` to a resource name.
fn push_blob_path(name: &mut String, function: DigestFunction, digest: &Digest) {
    name.push_str("blobs/");
    // REAPI requires leaving out the functions that predate this component of resource names,
    // which servers tell apart by the lengths of their hashes.
    if !matches!(
        function,
        DigestFunction::Md5
            | DigestFunction::Murmur3
            | DigestFunction::Sha1
            | DigestFunction::Sha256
            | DigestFunction::Sha384
            | DigestFunction::Sha512
            | DigestFunction::Vso
    ) {
        name.push_str(&digest::name(function).to_ascii_lowercase());
        name.push('/');
    }
    name.push_str(&digest.hash);
    name.push('/');
    name.push_str(&digest.size_bytes.to_string());
}

/// The digest functions that a server with `capabilities` supports for both its CAS and, if it
/// executes actions, its executor, in the order it lists them.
fn server_digest_functions(capabilities: &reapi::ServerCapabilities) -> Vec<DigestFunction> {
    let mut functions = capabilities
        .cache_capabilities
        .iter()
        .flat_map(|cache| &cache.digest_functions)
        .filter_map(|value| DigestFunction::try_from(*value).ok())
        .filter(|function| *function != DigestFunction::Unknown)
        .collect::<Vec<_>>();
    if let Some(execution) = capabilities
        .execution_capabilities
        .as_ref()
        .filter(|execution| execution.exec_enabled)
    {
        // Servers that predate the list name one function.
        let executable = if execution.digest_functions.is_empty() {
            std::slice::from_ref(&execution.digest_function)
        } else {
            execution.digest_functions.as_slice()
        };
        functions.retain(|function| executable.contains(&(*function as i32)));
    }
    functions
}

/// The digest function to use with a server that has `capabilities`: `requested` if the server
/// supports it, or else the first of [`PREFERRED`] that it supports.
fn choose_digest_function(
    capabilities: &reapi::ServerCapabilities,
    requested: Option<DigestFunction>,
) -> Result<DigestFunction, Status> {
    let supported = server_digest_functions(capabilities);
    let supported_names = if supported.is_empty() {
        "none".to_owned()
    } else {
        digest::names(supported.iter().copied())
    };
    match requested {
        Some(function) if !SUPPORTED.contains(&function) => Err(Status::unimplemented(
            digest::Unsupported(function).to_string(),
        )),
        Some(function) if supported.contains(&function) => Ok(function),
        Some(function) => Err(Status::failed_precondition(format!(
            "the remote service doesn't support {} digests, which --digest_function asks for: \
             it supports {supported_names}",
            digest::name(function)
        ))),
        None => PREFERRED
            .into_iter()
            .find(|function| supported.contains(function))
            .ok_or_else(|| {
                Status::failed_precondition(format!(
                    "the remote service supports none of the digest functions that razel chooses \
                     by itself ({}): it supports {supported_names}. Choose one with \
                     --digest_function",
                    digest::names(PREFERRED)
                ))
            }),
    }
}

/// The endpoint that a URI like those of Bazel's `--remote_executor` names.
fn endpoint(target: &str) -> anyhow::Result<Endpoint> {
    use anyhow::Context;

    let (tls, authority) = if let Some(authority) = target.strip_prefix("grpc://") {
        (false, authority)
    } else if let Some(authority) = target.strip_prefix("grpcs://") {
        (true, authority)
    } else if target.contains("://") || target.starts_with("unix:") {
        anyhow::bail!(
            "remote endpoint `{target}` is not supported: use `grpc://` or `grpcs://` URIs"
        );
    } else {
        // Like Bazel, a URI without a scheme uses TLS.
        (true, target)
    };
    let uri = format!("{}://{authority}", if tls { "https" } else { "http" });
    let endpoint = Endpoint::from_shared(uri)
        .with_context(|| format!("invalid remote endpoint `{target}`"))?
        .initial_connection_window_size(CONNECTION_WINDOW)
        .initial_stream_window_size(STREAM_WINDOW);
    if tls {
        install_tls_cryptography()?;
        return endpoint
            .tls_config(ClientTlsConfig::new().with_native_roots())
            .with_context(|| format!("failed to configure TLS for remote endpoint `{target}`"));
    }
    Ok(endpoint)
}

/// Makes [Graviola] the cryptography of rustls, which tonic uses for TLS, unless the process has
/// chosen some already.
///
/// tonic can only build in C-based cryptography (AWS-LC or *ring*), which needs a C toolchain to
/// build razel. Graviola is written in Rust, and its assembly in Rust's inline assembly, so razel
/// builds with only a Rust toolchain, and links no C library. tonic uses whatever cryptography the
/// process installs for rustls. Graviola needs a CPU from about 2013 or later: on x86-64 with AES,
/// AVX2, ADX, BMI and PCLMULQDQ, and on AArch64 with AES, NEON, PMULL and SHA-2.
///
/// [Graviola]: https://github.com/ctz/graviola
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
fn install_tls_cryptography() -> anyhow::Result<()> {
    static INSTALL: std::sync::Once = std::sync::Once::new();
    INSTALL.call_once(|| {
        // This fails only if the process has chosen its cryptography already, which then serves.
        let _ = rustls_graviola::default_provider().install_default();
    });
    Ok(())
}

/// Graviola, razel's cryptography for TLS, supports only x86-64 and AArch64.
#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
fn install_tls_cryptography() -> anyhow::Result<()> {
    anyhow::bail!("razel supports TLS (`grpcs://`) only on x86-64 and AArch64: use `grpc://`")
}

/// The `ExecuteResponse` of a finished execution operation.
fn execute_response(operation: Operation) -> Result<reapi::ExecuteResponse, Status> {
    let response = match operation.result {
        Some(operation::Result::Response(response))
            if type_name(&response.type_url) == EXECUTE_RESPONSE_TYPE_NAME =>
        {
            reapi::ExecuteResponse::decode(response.value.as_slice()).map_err(|error| {
                Status::internal(format!("invalid ExecuteResponse from server: {error}"))
            })?
        }
        Some(operation::Result::Response(response)) => {
            return Err(Status::internal(format!(
                "execution operation has a response of unexpected type `{}`",
                response.type_url
            )));
        }
        Some(operation::Result::Error(status)) => return Err(rpc_status(status)),
        None => {
            return Err(Status::internal(
                "execution operation finished without a result",
            ));
        }
    };
    match response.status.clone() {
        Some(status) if status.code != Code::Ok as i32 => Err(rpc_status(status)),
        _ => Ok(response),
    }
}

/// The fully qualified name of the message type that the `type_url` of a protobuf `Any` names:
/// the last segment of its path. Its prefix is usually `type.googleapis.com/`, but needn't be.
fn type_name(type_url: &str) -> &str {
    type_url.rsplit('/').next().unwrap_or(type_url)
}

/// The `Status` that a `google.rpc.Status` message describes, keeping its details.
fn rpc_status(status: rpc::Status) -> Status {
    let details = Bytes::from(status.encode_to_vec());
    Status::with_details(Code::from(status.code), status.message, details)
}

/// Checks that a blob's contents, as they arrive, match its digest.
struct Verifier {
    expected: Digest,
    expected_size: u64,
    hasher: Hasher,
}

impl Verifier {
    fn new(function: DigestFunction, expected: &Digest) -> Result<Self, Status> {
        let Ok(expected_size) = u64::try_from(expected.size_bytes) else {
            return Err(Status::invalid_argument(format!(
                "digest {} has a negative size",
                digest::display(expected)
            )));
        };
        let hasher = Hasher::new(function, expected_size)
            .map_err(|error| Status::unimplemented(error.to_string()))?;
        Ok(Self {
            expected: expected.clone(),
            expected_size,
            hasher,
        })
    }

    fn update(&mut self, data: &[u8]) -> Result<(), Status> {
        self.hasher.update(data);
        if self.hasher.size() > self.expected_size {
            return Err(self.mismatch());
        }
        Ok(())
    }

    fn finish(self) -> Result<(), Status> {
        let mismatch = self.mismatch();
        if self.hasher.finish().as_ref() == Some(&self.expected) {
            Ok(())
        } else {
            Err(mismatch)
        }
    }

    fn mismatch(&self) -> Status {
        Status::data_loss(format!(
            "contents of blob {} from the CAS don't match its digest",
            digest::display(&self.expected)
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rbe::testing::{self, digest};

    fn sha256(data: &[u8]) -> Digest {
        digest(DigestFunction::Sha256, data)
    }

    /// Capabilities of a server whose CAS supports `cache`, and whose executor, if `execution` is
    /// given, supports those functions.
    fn capabilities(
        cache: &[DigestFunction],
        execution: Option<(DigestFunction, &[DigestFunction])>,
    ) -> reapi::ServerCapabilities {
        let values = |functions: &[DigestFunction]| {
            functions
                .iter()
                .map(|function| *function as i32)
                .collect::<Vec<_>>()
        };
        reapi::ServerCapabilities {
            cache_capabilities: Some(reapi::CacheCapabilities {
                digest_functions: values(cache),
                ..Default::default()
            }),
            execution_capabilities: execution.map(|(legacy, functions)| {
                reapi::ExecutionCapabilities {
                    digest_function: legacy as i32,
                    digest_functions: values(functions),
                    exec_enabled: true,
                    ..Default::default()
                }
            }),
            ..Default::default()
        }
    }

    #[test]
    fn chooses_the_most_preferred_function_that_the_server_supports() {
        use DigestFunction::*;
        let choose = |capabilities: &reapi::ServerCapabilities| {
            choose_digest_function(capabilities, None).map_err(|status| status.code())
        };
        // Whatever the server's order.
        assert_eq!(choose(&capabilities(&[Sha256, Blake3], None)), Ok(Blake3));
        assert_eq!(
            choose(&capabilities(&[Md5, Sha256, Sha1], None)),
            Ok(Sha256)
        );
        assert_eq!(choose(&capabilities(&[Sha384, Sha512], None)), Ok(Sha512));
        // Only functions that both the CAS and the executor support.
        assert_eq!(
            choose(&capabilities(&[Sha256, Blake3], Some((Sha256, &[Sha256])))),
            Ok(Sha256)
        );
        assert_eq!(
            choose(&capabilities(
                &[Sha256, Blake3],
                Some((Sha256, &[Sha256, Blake3]))
            )),
            Ok(Blake3)
        );
        // An executor that predates the list of functions names one.
        assert_eq!(
            choose(&capabilities(&[Sha256, Blake3], Some((Sha256, &[])))),
            Ok(Sha256)
        );

        // Razel doesn't choose insecure functions by itself, nor ones it can't compute.
        for cache in [
            &[Md5, Sha1][..],
            &[Murmur3, Gitsha1],
            &[Sha256tree, Vso],
            &[],
        ] {
            let error = choose_digest_function(&capabilities(cache, None), None).unwrap_err();
            assert_eq!(error.code(), Code::FailedPrecondition);
            assert!(error.message().contains("--digest_function"), "{error}");
        }
        let error =
            choose_digest_function(&capabilities(&[Blake3], Some((Sha256, &[Sha256]))), None)
                .unwrap_err();
        assert!(error.message().contains("it supports none"), "{error}");
    }

    #[test]
    fn uses_the_requested_function_if_the_server_supports_it() {
        use DigestFunction::*;
        let server = capabilities(&[Sha256, Blake3, Md5, Sha256tree], None);
        for function in [Sha256, Md5, Blake3] {
            assert_eq!(
                choose_digest_function(&server, Some(function)).unwrap(),
                function
            );
        }
        let error = choose_digest_function(&server, Some(Sha1)).unwrap_err();
        assert_eq!(error.code(), Code::FailedPrecondition);
        assert!(
            error.message().contains("doesn't support SHA1 digests")
                && error
                    .message()
                    .contains("it supports SHA256, BLAKE3, MD5, SHA256TREE"),
            "{error}"
        );
        // Even if the server supports it.
        let error = choose_digest_function(&server, Some(Sha256tree)).unwrap_err();
        assert_eq!(error.code(), Code::Unimplemented);
    }

    #[test]
    fn endpoints_follow_bazel_schemes() {
        let uri = |target| endpoint(target).map(|endpoint| endpoint.uri().to_string());
        assert_eq!(
            uri("grpc://localhost:8980").unwrap(),
            "http://localhost:8980/"
        );
        assert_eq!(
            uri("grpcs://remote.example.com").unwrap(),
            "https://remote.example.com/"
        );
        assert_eq!(
            uri("remote.example.com:443").unwrap(),
            "https://remote.example.com:443/"
        );
        for target in [
            "http://localhost:8080",
            "unix:/tmp/socket",
            "unix:///tmp/socket",
        ] {
            assert!(uri(target).is_err(), "{target}");
        }
    }

    #[tokio::test]
    async fn resource_names_include_the_instance_name() {
        let digest = sha256(b"hello");
        let sha256 = DigestFunction::Sha256;
        let client = RemoteClient::connect_lazy("grpc://localhost:1", "").unwrap();
        assert_eq!(
            client.blob_resource_name(sha256, &digest),
            format!("blobs/{}/5", digest.hash)
        );
        let client = RemoteClient::connect_lazy("grpc://localhost:1", "a/b").unwrap();
        assert_eq!(
            client.blob_resource_name(sha256, &digest),
            format!("a/b/blobs/{}/5", digest.hash)
        );
        let upload = client.upload_resource_name(sha256, &digest);
        let uuid = upload
            .strip_prefix("a/b/uploads/")
            .and_then(|rest| rest.strip_suffix(&format!("/blobs/{}/5", digest.hash)))
            .unwrap();
        assert!(uuid::Uuid::parse_str(uuid).is_ok(), "{upload}");
    }

    #[test]
    fn resource_names_name_newer_digest_functions() {
        use DigestFunction::*;
        let digest = Digest {
            hash: "abc".to_owned(),
            size_bytes: 5,
        };
        let path = |function| {
            let mut name = String::new();
            push_blob_path(&mut name, function, &digest);
            name
        };
        for function in [Md5, Murmur3, Sha1, Sha256, Sha384, Sha512, Vso] {
            assert_eq!(path(function), "blobs/abc/5", "{function:?}");
        }
        assert_eq!(path(Blake3), "blobs/blake3/abc/5");
        assert_eq!(path(Gitsha1), "blobs/gitsha1/abc/5");
        assert_eq!(path(Sha256tree), "blobs/sha256tree/abc/5");
    }

    #[tokio::test]
    async fn capabilities_describe_the_cache_and_executor() {
        let client = testing::client();
        let capabilities = client.capabilities().await.unwrap();
        let mut functions = server_digest_functions(capabilities);
        functions
            .sort_by_key(|function| super::digest::PREFERRED.iter().position(|f| f == function));
        assert_eq!(functions, testing::DIGEST_FUNCTIONS);
        assert!(
            capabilities
                .execution_capabilities
                .as_ref()
                .unwrap()
                .exec_enabled
        );
        assert!(client.max_batch_total_size().await.unwrap() > 0);
    }

    #[tokio::test]
    async fn clients_negotiate_digest_functions_with_the_test_service() {
        assert_eq!(
            testing::client().digest_function().await.unwrap(),
            super::digest::DEFAULT
        );
        for (client, function) in testing::clients() {
            assert_eq!(client.digest_function().await.unwrap(), function);
            // Clones share the choice.
            assert_eq!(client.clone().digest_function().await.unwrap(), function);
            assert_eq!(
                client.digest_of(b"hello").await.unwrap(),
                digest(function, b"hello")
            );
        }
        let client = testing::client().with_digest_function(DigestFunction::Sha512);
        assert_eq!(
            client.digest_function().await.unwrap_err().code(),
            Code::FailedPrecondition
        );
        let error = client.find_missing_blobs([]).await.unwrap_err();
        assert_eq!(error.code(), Code::FailedPrecondition);
    }

    #[tokio::test]
    async fn digest_functions_have_separate_blobs() {
        let data = Bytes::from_static(b"digest_functions_have_separate_blobs");
        let blake3 = testing::client().with_digest_function(DigestFunction::Blake3);
        let sha256 = testing::client().with_digest_function(DigestFunction::Sha256);
        let blake3_digest = blake3.digest_of(&data).await.unwrap();
        blake3
            .upload_blobs([(blake3_digest.clone(), data.clone())])
            .await
            .unwrap();
        // Uploading the contents under BLAKE3 doesn't upload them under SHA-256.
        let sha256_digest = sha256.digest_of(&data).await.unwrap();
        assert_eq!(
            sha256
                .find_missing_blobs([sha256_digest.clone()])
                .await
                .unwrap(),
            [sha256_digest]
        );
        assert_eq!(blake3.read_blob(&blake3_digest).await.unwrap(), data);
    }

    #[tokio::test]
    async fn blobs_round_trip_through_batches() {
        for (client, function) in testing::clients() {
            let blobs = [
                &b"blobs_round_trip_through_batches: one"[..],
                b"blobs_round_trip_through_batches: two",
            ]
            .map(|data| (digest(function, data), Bytes::from_static(data)));
            let digests = blobs.iter().map(|(digest, _)| digest.clone());

            assert_eq!(
                client
                    .find_missing_blobs(digests.clone())
                    .await
                    .unwrap()
                    .len(),
                2
            );
            client.batch_update_blobs(blobs.clone()).await.unwrap();
            assert!(
                client
                    .find_missing_blobs(digests.clone())
                    .await
                    .unwrap()
                    .is_empty()
            );

            let mut read = client.batch_read_blobs(digests).await.unwrap();
            read.sort_by(|left, right| left.0.hash.cmp(&right.0.hash));
            let mut expected = blobs.to_vec();
            expected.sort_by(|left, right| left.0.hash.cmp(&right.0.hash));
            for ((digest, data), (expected_digest, expected_data)) in read.into_iter().zip(expected)
            {
                assert_eq!(digest, expected_digest);
                assert_eq!(data.unwrap(), expected_data);
            }
            for (digest, data) in blobs {
                assert_eq!(client.read_blob(&digest).await.unwrap(), data);
            }
        }
    }

    #[tokio::test]
    async fn large_blobs_round_trip_through_byte_stream() {
        // Larger than a batch, and than a write request.
        let data = Bytes::from(
            (0..3 * DEFAULT_MAX_BATCH_TOTAL_SIZE / 2)
                .map(|index| (index % 251) as u8)
                .collect::<Vec<_>>(),
        );
        for (client, function) in testing::clients() {
            let digest = digest(function, &data);
            client
                .upload_blobs([(digest.clone(), data.clone())])
                .await
                .unwrap();
            assert!(
                client
                    .find_missing_blobs([digest.clone()])
                    .await
                    .unwrap()
                    .is_empty()
            );
            assert_eq!(client.read_blob(&digest).await.unwrap(), data);
            // Writing it again finds it already there.
            client.write_blob(&digest, data.clone()).await.unwrap();

            let chunks = client
                .read_blob_stream(&digest)
                .await
                .unwrap()
                .try_collect::<Vec<_>>()
                .await
                .unwrap();
            assert!(chunks.len() > 1);
            assert_eq!(chunks.concat(), data);
        }
    }

    #[tokio::test]
    async fn large_blobs_are_read_in_parts() {
        let client = testing::client();
        let part = READ_PART_SIZE as usize;
        for size in [part - 1, part, part + 1, 3 * part, 3 * part + 7] {
            let mut data = b"large_blobs_are_read_in_parts".to_vec();
            data.extend((data.len()..size).map(|index| (index % 253) as u8));
            let data = Bytes::from(data);
            let digest = client.digest_of(&data).await.unwrap();
            client
                .upload_blobs([(digest.clone(), data.clone())])
                .await
                .unwrap();
            let chunks = client
                .read_blob_stream(&digest)
                .await
                .unwrap()
                .try_collect::<Vec<_>>()
                .await
                .unwrap();
            if size > part {
                // Each part arrives whole, in order.
                assert_eq!(chunks.len(), size.div_ceil(part), "{size}");
                assert!(
                    chunks[..chunks.len() - 1]
                        .iter()
                        .all(|chunk| chunk.len() == part)
                );
            }
            assert_eq!(chunks.concat(), data, "{size}");
        }
    }

    #[test]
    fn lookups_stay_within_the_message_size_limit() {
        let digests = (0..100u64)
            .map(|index| Digest {
                hash: format!("{index:064x}"),
                size_bytes: (index * 1000) as i64,
            })
            .collect::<Vec<_>>();
        let request = |blob_digests: Vec<Digest>| reapi::FindMissingBlobsRequest {
            instance_name: "instance".to_owned(),
            blob_digests,
            digest_function: DigestFunction::Sha256.into(),
        };
        let overhead = request(Vec::new()).encoded_len();
        for limit in [overhead + 1, 500, 1000, 4096, usize::MAX] {
            let lookups = lookups(digests.clone(), overhead, limit);
            // In order, each digest once.
            assert_eq!(lookups.concat(), digests, "{limit}");
            for lookup in &lookups {
                let encoded = request(lookup.clone()).encoded_len();
                assert!(encoded <= limit || lookup.len() == 1, "{limit}: {encoded}");
                // A response listing every digest as missing is no larger.
                let response = reapi::FindMissingBlobsResponse {
                    missing_blob_digests: lookup.clone(),
                };
                assert!(response.encoded_len() <= encoded);
            }
            if limit == usize::MAX {
                assert_eq!(lookups.len(), 1);
            }
        }
        assert!(lookups([], overhead, MAX_MESSAGE_SIZE).is_empty());
    }

    #[tokio::test]
    async fn requests_can_be_spawned() {
        // `tokio::spawn` needs futures that are `Send` for all lifetimes, which the compiler
        // can't prove of some that hold borrowing closures across `.await`s.
        fn spawnable<F: std::future::Future + Send + 'static>(_: F) {}
        let client = RemoteClient::connect_lazy("grpc://127.0.0.1:1", "").unwrap();
        let digest = sha256(b"");
        let action = (client.clone(), digest.clone());
        spawnable(async move { action.0.execute(&action.1, false).await });
        let action = (client.clone(), digest.clone());
        spawnable(async move { action.0.get_action_result(&action.1).await });
        let blob = (client.clone(), digest.clone());
        spawnable(async move { blob.0.read_blob(&blob.1).await });
        let blob = (client.clone(), digest.clone());
        spawnable(async move { blob.0.read_blob_stream(&blob.1).await });
        let blob = (client.clone(), digest.clone());
        spawnable(async move { blob.0.write_blob(&blob.1, Bytes::new()).await });
        let lookup = client.clone();
        spawnable(async move { lookup.find_missing_blobs([digest]).await });
        spawnable(async move { client.upload_blobs([]).await });
    }

    #[test]
    fn budgets_limit_what_is_taken_at_once() {
        let budget = Budget::new(100);
        let first = budget.take(60).now_or_never().unwrap();
        // A share larger than what's left waits for it.
        assert!(budget.take(50).now_or_never().is_none());
        let second = budget.take(40).now_or_never().unwrap();
        drop(first);
        // A share larger than the whole budget takes all of it, once it's free.
        assert!(budget.take(1000).now_or_never().is_none());
        drop(second);
        let all = budget.take(1000).now_or_never().unwrap();
        assert_eq!(budget.available.available_permits(), 0);
        drop(all);
        assert_eq!(budget.available.available_permits(), 100);
    }

    #[tokio::test]
    async fn uploads_wait_for_their_share_of_the_budget() {
        const BUDGET: usize = 64 * 1024;
        for (client, function) in testing::clients() {
            let client = client.with_upload_budget(BUDGET);
            // Small blobs for batches, and blobs larger than the budget for ByteStream.
            let blobs = (0..100)
                .map(|index| format!("uploads_wait_for_their_share {index} {}", "x".repeat(1000)))
                .chain((0..3).map(|index| {
                    format!(
                        "uploads_wait_for_their_share {index} {}",
                        "y".repeat(BUDGET * 3)
                    )
                }))
                .map(|data| (digest(function, data.as_bytes()), Bytes::from(data)))
                .collect::<Vec<_>>();
            let digests = blobs
                .iter()
                .map(|(digest, _)| digest.clone())
                .collect::<Vec<_>>();

            // While the whole budget is taken, uploads wait.
            let taken = client.upload_budget.take(BUDGET).await;
            let upload = tokio::spawn({
                let client = client.clone();
                let blobs = blobs.clone();
                async move { client.upload_blobs(blobs).await }
            });
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            assert!(!upload.is_finished(), "{function:?}");
            assert_eq!(
                client.find_missing_blobs(digests.clone()).await.unwrap(),
                digests
            );

            drop(taken);
            upload.await.unwrap().unwrap();
            assert!(client.find_missing_blobs(digests).await.unwrap().is_empty());
            // Uploads give their shares back.
            assert_eq!(client.upload_budget.available.available_permits(), BUDGET);
        }
    }

    #[test]
    fn execute_responses_are_found_by_type_name() {
        use bazel_remote_apis::google::protobuf::Any;

        let finished = |type_url: &str, response: &reapi::ExecuteResponse| Operation {
            name: "operation".to_owned(),
            done: true,
            result: Some(operation::Result::Response(Any {
                type_url: type_url.to_owned(),
                value: response.encode_to_vec(),
            })),
            ..Default::default()
        };
        let response = reapi::ExecuteResponse {
            result: Some(reapi::ActionResult {
                exit_code: 3,
                ..Default::default()
            }),
            ..Default::default()
        };
        // Whatever the prefix of the type's URL.
        for type_url in [
            "type.googleapis.com/build.bazel.remote.execution.v2.ExecuteResponse",
            "example.com/types/build.bazel.remote.execution.v2.ExecuteResponse",
            "/build.bazel.remote.execution.v2.ExecuteResponse",
        ] {
            assert_eq!(
                execute_response(finished(type_url, &response)).unwrap(),
                response,
                "{type_url}"
            );
        }
        for type_url in [
            "type.googleapis.com/google.rpc.Status",
            "type.googleapis.com/build.bazel.remote.execution.v2.ExecuteResponses",
            "type.googleapis.com/build.bazel.remote.execution.v2.ExecuteResponse/",
            "build.bazel.remote.execution.v2.ExecuteResponse/other",
        ] {
            let error = execute_response(finished(type_url, &response)).unwrap_err();
            assert_eq!(error.code(), Code::Internal, "{type_url}");
            assert!(error.message().contains("unexpected type"), "{error}");
        }

        // A response's status is the execution's.
        let failed = reapi::ExecuteResponse {
            status: Some(rpc::Status {
                code: Code::FailedPrecondition as i32,
                message: "missing inputs".to_owned(),
                ..Default::default()
            }),
            ..response
        };
        let type_url = "example.com/build.bazel.remote.execution.v2.ExecuteResponse";
        let error = execute_response(finished(type_url, &failed)).unwrap_err();
        assert_eq!(error.code(), Code::FailedPrecondition);
        assert_eq!(error.message(), "missing inputs");
    }

    #[test]
    fn batches_stay_within_the_message_size_limit() {
        let request = |instance_name: &str, blobs: &[(Digest, Bytes)]| {
            reapi::BatchUpdateBlobsRequest {
                instance_name: instance_name.to_owned(),
                requests: blobs
                    .iter()
                    .map(
                        |(digest, data)| reapi::batch_update_blobs_request::Request {
                            digest: Some(digest.clone()),
                            data: data.to_vec(),
                            ..Default::default()
                        },
                    )
                    .collect(),
                digest_function: DigestFunction::Sha256.into(),
            }
            .encoded_len()
        };
        let blob = |size: usize| {
            let data = Bytes::from(vec![7; size]);
            (sha256(&data), data)
        };

        // A long instance name leaves too little room in a message for a blob that would
        // otherwise fit, so ByteStream uploads it.
        let instance_name = "i".repeat(1024);
        let overhead = request(&instance_name, &[]);
        let large = blob(MAX_MESSAGE_SIZE - 256);
        assert!(request("", std::slice::from_ref(&large)) <= MAX_MESSAGE_SIZE);
        assert!(request(&instance_name, std::slice::from_ref(&large)) > MAX_MESSAGE_SIZE);
        let (batched, streamed) = batches([large.clone()], overhead, MAX_MESSAGE_SIZE);
        assert!(batched.is_empty());
        assert_eq!(streamed, std::slice::from_ref(&large));
        let (batched, streamed) = batches([large.clone()], request("", &[]), MAX_MESSAGE_SIZE);
        assert_eq!(batched, [vec![large]]);
        assert!(streamed.is_empty());

        // Batches are as full as they can be, and no fuller.
        let blobs = [1, 1000, 3000, 10, 5000, 4000, 100, 20_000, 2000]
            .map(blob)
            .to_vec();
        for limit in [
            overhead + 1,
            overhead + 1100,
            overhead + 5100,
            10_000,
            100_000,
        ] {
            let (batched, streamed) = batches(blobs.clone(), overhead, limit);
            for blob in &streamed {
                assert!(
                    request(&instance_name, std::slice::from_ref(blob)) > limit,
                    "{limit}"
                );
            }
            for (index, batch) in batched.iter().enumerate() {
                assert!(!batch.is_empty());
                assert!(request(&instance_name, batch) <= limit, "{limit}");
                // The next batch's first blob didn't fit in this one.
                if let Some(next) = batched.get(index + 1) {
                    let fuller = [&batch[..], &next[..1]].concat();
                    assert!(request(&instance_name, &fuller) > limit, "{limit}");
                }
            }
            // Every blob once, and the batched ones in order.
            let mut all = batched.concat();
            let mut expected = blobs.clone();
            expected.retain(|blob| !streamed.contains(blob));
            assert_eq!(all, expected, "{limit}");
            all.extend(streamed);
            assert_eq!(all.len(), blobs.len());
        }
    }

    #[test]
    fn missing_digests_keep_the_order_of_the_request() {
        let [a, b, c, d] = [&b"a"[..], b"b", b"c", b"d"].map(sha256);
        let requested = vec![a.clone(), b.clone(), c.clone(), a.clone()];
        // Whatever the order of the response, and though it lists a digest once, or one that
        // wasn't requested.
        assert_eq!(
            in_order(requested.clone(), vec![c.clone(), d, a.clone()]),
            [a.clone(), c.clone(), a.clone()]
        );
        assert_eq!(
            in_order(requested.clone(), vec![b.clone(), a.clone()]),
            [a.clone(), b, a]
        );
        assert!(in_order(requested, Vec::new()).is_empty());
    }

    #[tokio::test]
    async fn parts_must_be_exactly_the_bytes_asked_for() {
        let collect = |chunks: Vec<Result<&'static [u8], Status>>| {
            let chunks = chunks.into_iter().map(|chunk| chunk.map(<[u8]>::to_vec));
            collect_part(stream::iter(chunks), 100, 6)
        };
        assert_eq!(collect(vec![Ok(b"abcdef")]).await.unwrap(), "abcdef");
        assert_eq!(
            collect(vec![Ok(b"ab"), Ok(b""), Ok(b"cdef"), Ok(b"")])
                .await
                .unwrap(),
            "abcdef"
        );
        for chunks in [
            // More, once all the bytes have arrived, or in the last response.
            vec![Ok(&b"abcdef"[..]), Ok(b"g")],
            vec![Ok(b"abc"), Ok(b"defg")],
            vec![Ok(b"abcdefg")],
            // Fewer.
            vec![Ok(b"abc")],
            vec![],
        ] {
            let error = collect(chunks).await.unwrap_err();
            assert_eq!(error.code(), Code::DataLoss, "{error}");
            assert!(error.message().contains("from offset 100"), "{error}");
        }
        // An error after all the bytes is the read's.
        let error = collect(vec![Ok(b"abcdef"), Err(Status::aborted("stopped"))])
            .await
            .unwrap_err();
        assert_eq!(error.code(), Code::Aborted);
    }

    #[tokio::test]
    async fn finds_missing_blobs_among_many_digests() {
        // Too many for one request or response of the largest size razel sends or receives.
        const COUNT: usize = 60_000;
        for (client, function) in testing::clients() {
            let digests = (0..COUNT)
                .map(|index| {
                    digest(
                        function,
                        format!("finds_missing_blobs_among_many_digests {index}").as_bytes(),
                    )
                })
                .collect::<Vec<_>>();
            let request = reapi::FindMissingBlobsRequest {
                blob_digests: digests.clone(),
                ..Default::default()
            };
            assert!(request.encoded_len() > MAX_MESSAGE_SIZE);

            // Some of them are in the CAS.
            let present = [7, COUNT / 2, COUNT - 1];
            client
                .upload_blobs(present.map(|index| {
                    let data = format!("finds_missing_blobs_among_many_digests {index}");
                    (digests[index].clone(), Bytes::from(data))
                }))
                .await
                .unwrap();
            let missing = client.find_missing_blobs(digests.clone()).await.unwrap();
            let expected = digests
                .iter()
                .enumerate()
                .filter(|(index, _)| !present.contains(index))
                .map(|(_, digest)| digest.clone())
                .collect::<Vec<_>>();
            assert_eq!(missing, expected, "{function:?}");
        }
    }

    #[tokio::test]
    async fn upload_blobs_batches_many_small_blobs() {
        for (client, function) in testing::clients() {
            let blobs = (0..100)
                .map(|index| {
                    let data = Bytes::from(format!(
                        "upload_blobs_batches_many_small_blobs {index} {}",
                        "x".repeat(4096)
                    ));
                    (digest(function, &data), data)
                })
                .collect::<Vec<_>>();
            client.upload_blobs(blobs.clone()).await.unwrap();
            assert!(
                client
                    .find_missing_blobs(blobs.iter().map(|(digest, _)| digest.clone()))
                    .await
                    .unwrap()
                    .is_empty()
            );
            for (digest, data) in blobs {
                assert_eq!(client.read_blob(&digest).await.unwrap(), data);
            }
        }
    }

    #[tokio::test]
    async fn empty_blob_needs_no_request() {
        // No server listens here, so any request would fail.
        let client = RemoteClient::connect_lazy("grpc://127.0.0.1:1", "").unwrap();
        // As if the client had chosen its digest function.
        client.digest_function.set(DigestFunction::Blake3).unwrap();
        let empty = digest(DigestFunction::Blake3, b"");
        assert!(client.read_blob(&empty).await.unwrap().is_empty());
        assert!(client.find_missing_blobs([]).await.unwrap().is_empty());
        client.upload_blobs([(empty, Bytes::new())]).await.unwrap();
    }

    #[tokio::test]
    async fn reads_check_contents_against_digests() {
        for (client, function) in testing::clients() {
            let data = Bytes::from_static(b"reads_check_contents_against_digests");
            let digest = digest(function, &data);
            client
                .upload_blobs([(digest.clone(), data.clone())])
                .await
                .unwrap();

            let missing = super::digest::digest_of(
                function,
                b"reads_check_contents_against_digests: missing",
            )
            .unwrap();
            let Err(error) = client.read_blob_stream(&missing).await else {
                panic!("streamed a blob missing from the CAS");
            };
            assert_eq!(error.code(), Code::NotFound);
            assert_eq!(
                client.read_blob(&missing).await.unwrap_err().code(),
                Code::NotFound
            );
            // A missing blob that would be read in parts fails the same way.
            let missing_large = Digest {
                size_bytes: 3 * READ_PART_SIZE as i64,
                ..missing.clone()
            };
            let Err(error) = client.read_blob_stream(&missing_large).await else {
                panic!("streamed a large blob missing from the CAS");
            };
            assert_eq!(error.code(), Code::NotFound);
            // Reading a blob doesn't allocate for its size before the CAS has it, so a size that
            // razel can't allocate fails as a missing blob.
            let missing_huge = Digest {
                size_bytes: i64::MAX,
                ..missing.clone()
            };
            assert_eq!(
                client.read_blob(&missing_huge).await.unwrap_err().code(),
                Code::NotFound
            );

            let wrong_empty = Digest {
                hash: digest.hash.clone(),
                size_bytes: 0,
            };
            assert_eq!(
                client.read_blob(&wrong_empty).await.unwrap_err().code(),
                Code::DataLoss
            );
            let negative = Digest {
                hash: digest.hash.clone(),
                size_bytes: -1,
            };
            assert_eq!(
                client.read_blob(&negative).await.unwrap_err().code(),
                Code::InvalidArgument
            );
            assert_eq!(
                client
                    .write_blob(&digest, data.slice(1..))
                    .await
                    .unwrap_err()
                    .code(),
                Code::InvalidArgument
            );
        }
    }

    #[test]
    fn buffers_for_blobs_are_allocated_fallibly() {
        let digest = |size_bytes| Digest {
            hash: "abc".to_owned(),
            size_bytes,
        };
        assert!(buffer_for(&digest(0)).unwrap().is_empty());
        assert!(buffer_for(&digest(1000)).unwrap().capacity() >= 1000);
        for size in [i64::MAX, -1] {
            let error = buffer_for(&digest(size)).unwrap_err();
            assert_eq!(error.code(), Code::ResourceExhausted, "{size}");
            assert!(error.message().contains("too large"), "{error}");
        }
    }

    #[test]
    fn verifier_checks_sizes_and_hashes() {
        for function in SUPPORTED {
            let expected = digest(function, b"contents");
            let verify = |chunks: &[&[u8]]| {
                let mut verifier = Verifier::new(function, &expected)?;
                for chunk in chunks {
                    verifier.update(chunk)?;
                }
                verifier.finish()
            };
            verify(&[b"contents"]).unwrap();
            verify(&[b"con", b"", b"tents"]).unwrap();
            for chunks in [&[&b"content"[..]][..], &[b"contents", b"!"], &[b"CONTENTS"]] {
                assert_eq!(
                    verify(chunks).unwrap_err().code(),
                    Code::DataLoss,
                    "{function:?}"
                );
            }
        }
        let Err(error) = Verifier::new(DigestFunction::Vso, &sha256(b"")) else {
            panic!("verified a digest function that razel can't compute");
        };
        assert_eq!(error.code(), Code::Unimplemented);
    }

    #[tokio::test]
    async fn test_service_rejects_contents_that_dont_match_digests() {
        // So tests catch razel uploading wrong digests, as production services would.
        for (client, function) in testing::clients() {
            let digest = digest(
                function,
                b"test_service_rejects_contents_that_dont_match_digests",
            );
            let wrong =
                Bytes::from_static(b"TEST_SERVICE_REJECTS_CONTENTS_THAT_DONT_MATCH_DIGESTS");
            assert!(
                client
                    .batch_update_blobs([(digest.clone(), wrong.clone())])
                    .await
                    .is_err(),
                "{function:?}"
            );
            assert!(
                client.write_blob(&digest, wrong).await.is_err(),
                "{function:?}"
            );
            assert_eq!(
                client.find_missing_blobs([digest.clone()]).await.unwrap(),
                [digest]
            );
        }
    }

    #[tokio::test]
    async fn action_results_round_trip_through_the_action_cache() {
        for (client, function) in testing::clients() {
            let action_digest = digest(
                function,
                b"action_results_round_trip_through_the_action_cache",
            );
            assert_eq!(
                client.get_action_result(&action_digest).await.unwrap(),
                None
            );

            let stdout = Bytes::from_static(b"cached output");
            let stdout_digest = digest(function, &stdout);
            client
                .upload_blobs([(stdout_digest.clone(), stdout)])
                .await
                .unwrap();
            let result = reapi::ActionResult {
                exit_code: 3,
                stdout_digest: Some(stdout_digest),
                ..Default::default()
            };
            client
                .update_action_result(&action_digest, result.clone())
                .await
                .unwrap();
            let cached = client
                .get_action_result(&action_digest)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(cached.exit_code, result.exit_code);
            assert_eq!(cached.stdout_digest, result.stdout_digest);
        }
    }

    /// Uploads an action that runs `script` with the shell, and its inputs, returning its digest.
    #[cfg(unix)]
    async fn upload_shell_action(
        client: &RemoteClient,
        script: &str,
        inputs: &[(&str, &[u8])],
        output_paths: &[&str],
    ) -> Digest {
        use crate::rbe::tree::TreeBuilder;

        let function = client.digest_function().await.unwrap();
        let mut blobs = Vec::new();
        let mut tree = TreeBuilder::default();
        for (path, contents) in inputs {
            let digest = digest(function, contents);
            tree.add_file(path, digest.clone(), false).unwrap();
            blobs.push((digest, Bytes::copy_from_slice(contents)));
        }
        let tree = tree.build(function).unwrap();
        blobs.extend(tree.directories);

        let command = reapi::Command {
            arguments: vec!["/bin/sh".to_owned(), "-c".to_owned(), script.to_owned()],
            output_paths: output_paths.iter().map(|path| (*path).to_owned()).collect(),
            ..Default::default()
        };
        let command = Bytes::from(command.encode_to_vec());
        let command_digest = digest(function, &command);
        let action = reapi::Action {
            command_digest: Some(command_digest.clone()),
            input_root_digest: Some(tree.root),
            ..Default::default()
        };
        let action = Bytes::from(action.encode_to_vec());
        let action_digest = digest(function, &action);
        blobs.extend([(command_digest, command), (action_digest.clone(), action)]);
        client.upload_blobs(blobs).await.unwrap();
        action_digest
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn actions_execute_remotely() {
        for (client, function) in testing::clients() {
            actions_execute_remotely_with(client, function).await;
        }
    }

    #[cfg(unix)]
    async fn actions_execute_remotely_with(client: RemoteClient, function: DigestFunction) {
        let action_digest = upload_shell_action(
            &client,
            "tr a-z A-Z < input/greeting.txt > out.txt",
            &[("input/greeting.txt", b"actions_execute_remotely")],
            &["out.txt"],
        )
        .await;

        let response = client.execute(&action_digest, true).await.unwrap();
        let result = response.result.unwrap();
        assert_eq!(result.exit_code, 0);
        let [output] = result.output_files.as_slice() else {
            panic!("expected one output file: {:?}", result.output_files);
        };
        assert_eq!(output.path, "out.txt");
        // The service digests outputs with the action's digest function.
        assert_eq!(
            output.digest,
            Some(digest(function, b"ACTIONS_EXECUTE_REMOTELY"))
        );
        assert_eq!(
            client
                .read_blob(output.digest.as_ref().unwrap())
                .await
                .unwrap(),
            "ACTIONS_EXECUTE_REMOTELY"
        );

        // The worker caches the result, so executing the action again finds it.
        let cached = client.execute(&action_digest, false).await.unwrap();
        assert!(cached.cached_result);
        assert_eq!(cached.result.unwrap().output_files, result.output_files);
        assert!(
            client
                .get_action_result(&action_digest)
                .await
                .unwrap()
                .is_some()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn failing_actions_report_their_exit_code() {
        let client = testing::client();
        let action_digest = upload_shell_action(
            &client,
            "echo failing_actions_report_their_exit_code >&2; exit 7",
            &[],
            &[],
        )
        .await;
        let result = client
            .execute(&action_digest, true)
            .await
            .unwrap()
            .result
            .unwrap();
        assert_eq!(result.exit_code, 7);
        assert_eq!(
            client
                .read_blob(result.stderr_digest.as_ref().unwrap())
                .await
                .unwrap(),
            "failing_actions_report_their_exit_code\n"
        );
    }

    #[tokio::test]
    async fn executing_a_missing_action_fails() {
        let client = testing::client();
        let missing = client
            .digest_of(b"executing_a_missing_action_fails")
            .await
            .unwrap();
        let error = client.execute(&missing, true).await.unwrap_err();
        assert!(
            matches!(error.code(), Code::FailedPrecondition | Code::NotFound),
            "{error}"
        );
    }
}

/// Benchmarks of throughput to a distant service: the test service, behind a proxy that delays
/// traffic by `RAZEL_BENCH_RTT_MS` (200 ms by default). Run them with
/// `cargo test --release --bin razel throughput -- --ignored --nocapture --test-threads=1`.
///
/// The proxy doesn't model TCP's limits on what is in flight, which razel's connections would also
/// meet over a real network, nor bandwidth: everything runs on one machine.
#[cfg(test)]
mod throughput {
    use super::*;
    use crate::rbe::testenv;
    use std::time::{Duration, Instant};

    const MIB: f64 = 1024.0 * 1024.0;

    /// The round trip to the service: `RAZEL_BENCH_RTT_MS`, or 200 ms.
    fn round_trip() -> Duration {
        Duration::from_millis(env_or("RAZEL_BENCH_RTT_MS", 200))
    }

    /// How many bytes each benchmark moves: `RAZEL_BENCH_MIB` MiB, or 256 MiB.
    fn total_size() -> usize {
        env_or("RAZEL_BENCH_MIB", 256) as usize * 1024 * 1024
    }

    fn env_or(name: &str, default: u64) -> u64 {
        std::env::var(name).map_or(default, |value| value.parse().unwrap())
    }

    /// Contents of `size` bytes that no other run of the test has used.
    fn unique_contents(size: usize) -> Bytes {
        let seed = uuid::Uuid::new_v4();
        let mut data = Vec::with_capacity(size);
        let mut counter = 0u64;
        while data.len() < size {
            data.extend_from_slice(&blake3::hash(&[seed.as_bytes(), &counter.to_le_bytes()[..]].concat()).as_bytes()[..]);
            counter += 1;
        }
        data.truncate(size);
        Bytes::from(data)
    }

    fn report(what: &str, bytes: usize, elapsed: Duration) {
        eprintln!(
            "THROUGHPUT {what}: {:.0} MiB in {:.2}s = {:.1} MiB/s",
            bytes as f64 / MIB,
            elapsed.as_secs_f64(),
            bytes as f64 / MIB / elapsed.as_secs_f64()
        );
    }

    async fn client() -> RemoteClient {
        let nativelink = testenv::nativelink();
        let endpoint = testenv::with_latency(nativelink.endpoint(), round_trip()).await;
        let client = RemoteClient::connect_lazy(&endpoint, nativelink.instance_name()).unwrap();
        // Make every connection, and learn the capabilities, before timing anything, as a build
        // would have by the time it moves much data.
        client.digest_function().await.unwrap();
        let empty = client.digest_of(b"").await.unwrap();
        futures::future::try_join_all(
            (0..CONNECTIONS).map(|_| client.find_missing_blobs([empty.clone()])),
        )
        .await
        .unwrap();
        client
    }

    #[ignore = "a benchmark"]
    #[tokio::test(flavor = "multi_thread")]
    async fn throughput_of_one_large_blob() {
        let client = client().await;
        let data = unique_contents(total_size());
        let digest = client.digest_of(&data).await.unwrap();

        let start = Instant::now();
        client
            .upload_blobs([(digest.clone(), data.clone())])
            .await
            .unwrap();
        report("upload 1 blob", data.len(), start.elapsed());

        let start = Instant::now();
        let read = client.read_blob(&digest).await.unwrap();
        report("download 1 blob", data.len(), start.elapsed());
        assert_eq!(read, data);
    }

    #[ignore = "a benchmark"]
    #[tokio::test(flavor = "multi_thread")]
    async fn throughput_of_many_blobs() {
        let client = client().await;
        let blobs = (0..total_size() / (128 << 10))
            .map(|_| unique_contents(128 << 10))
            .collect::<Vec<_>>();
        let total = blobs.iter().map(Bytes::len).sum();
        let mut digests = Vec::new();
        for data in &blobs {
            digests.push(client.digest_of(data).await.unwrap());
        }

        let start = Instant::now();
        client
            .upload_blobs(digests.iter().cloned().zip(blobs.iter().cloned()))
            .await
            .unwrap();
        report("upload 128 KiB blobs", total, start.elapsed());

        let start = Instant::now();
        let read = stream::iter(&digests)
            .map(|digest| client.read_blob(digest))
            .buffered(MAX_CONCURRENT_UPLOADS)
            .try_collect::<Vec<_>>()
            .await
            .unwrap();
        report(
            "download 128 KiB blobs, 1024 at a time",
            total,
            start.elapsed(),
        );
        assert_eq!(read, blobs);
    }
}
