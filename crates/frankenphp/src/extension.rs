//! Extension workers: pools of PHP threads that host code sends messages or
//! requests to, port of upstream `workerextension.go`.
//!
//! The worker script receives each message as the argument of the callback
//! passed to `frankenphp_handle_request()`; the callback's return value is
//! sent back.

use std::sync::{Arc, Weak};

use bytes::Bytes;
use http::{HeaderMap, Request, Response, Version};
use http_body::Body;
use parking_lot::Mutex;

use crate::context::{ConnectionInfo, RequestContext, RequestData, RequestKind};
use crate::error::Error;
use crate::server::{RequestOptions, ResponseBody, Server};
use crate::value::PhpValue;
use crate::worker::{Worker, WorkerConfig};

/// Handle on an extension worker. It stays valid across runtime restarts
/// and targets the worker of the running instance.
#[derive(Default)]
pub struct WorkersHandle {
    worker: Mutex<Weak<Worker>>,
}

impl std::fmt::Debug for WorkersHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkersHandle")
            .field("running", &self.worker().is_some())
            .finish()
    }
}

impl WorkerConfig {
    /// Declares an extension worker and returns the handle used to send it work.
    pub fn extension(
        name: impl Into<String>,
        file: impl Into<String>,
        num: usize,
    ) -> (Self, Arc<WorkersHandle>) {
        let handle = Arc::new(WorkersHandle::default());
        let mut config = WorkerConfig::new(file).name(name).num(num);
        config.extension = Some(handle.clone());
        (config, handle)
    }
}

impl WorkersHandle {
    pub(crate) fn attach(&self, worker: &Arc<Worker>) {
        *self.worker.lock() = Arc::downgrade(worker);
    }

    pub(crate) fn worker(&self) -> Option<Arc<Worker>> {
        self.worker.lock().upgrade().filter(|w| !w.is_stopped())
    }

    /// Number of threads currently running the worker.
    pub fn num_threads(&self) -> usize {
        self.worker().map_or(0, |w| w.count_threads())
    }

    /// Passes `message` to the worker's handler and returns what it returned.
    /// Output written by the handler is logged.
    pub async fn send_message(&self, message: PhpValue) -> Result<Option<PhpValue>, Error> {
        let worker = self.worker().ok_or(Error::NotRunning)?;
        let rt = crate::runtime::runtime()
            .filter(|rt| rt.is_accepting())
            .ok_or(Error::NotRunning)?;

        let data = RequestData {
            kind: RequestKind::Message,
            method: String::new(),
            version: Version::HTTP_11,
            host: String::new(),
            raw_query: String::new(),
            headers: HeaderMap::new(),
            content_length: 0,
            connection: ConnectionInfo::default(),
            document_root: worker.directory(),
            doc_uri: String::new(),
            path_info: String::new(),
            script_name: String::new(),
            script_filename: worker.file_name.clone(),
            request_uri: String::new(),
            env: Vec::new(),
            body_timeout: None,
            on_informational: None,
            mercure_hub: None,
        };

        let (ctx, done) = RequestContext::headless(data, Some(worker));
        *ctx.message.lock() = Some(message);

        rt.dispatch(ctx.clone()).await.map_err(Error::Rejected)?;
        let _ = done.await;

        Ok(ctx.handler_return.lock().take())
    }

    /// Runs an HTTP request on the worker, with `$_SERVER` and the superglobals populated.
    pub async fn send_request<B>(
        &self,
        request: Request<B>,
        mut options: RequestOptions,
    ) -> Result<Response<ResponseBody>, Error>
    where
        B: Body<Data = Bytes> + Send + 'static,
        B::Error: std::fmt::Display + Send,
    {
        let worker = self.worker().ok_or(Error::NotRunning)?;
        let server = match &worker.server {
            Some(server) => server.clone(),
            None => Server::new(".")?,
        };

        if options.original_uri.is_none() {
            options.original_uri = request
                .uri()
                .path_and_query()
                .map(|pq| pq.as_str().to_owned());
        }

        server.handle_with_worker(request, options, Some(worker)).await
    }
}
