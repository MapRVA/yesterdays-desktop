//! Runs an import batch, uploading several files at once while keeping the
//! collection's image order the same as the folder's.
//!
//! One coordinator makes every API call, one at a time, so access-token
//! refreshes never race each other. A pool of workers does the uploads,
//! which are presigned PUTs straight to object storage and need no token.
//!
//! * **Staged** (the batch has a `pre_collection_id`): the server fixes each
//!   image's place in the review queue when its upload slot is allocated, so
//!   slots are allocated a chunk at a time in folder order, and uploads and
//!   commits may then finish in any order.
//! * **Direct**: an image's id is assigned when it's committed, so files
//!   upload ahead in parallel but are committed strictly in folder order.
//!
//! Either way the batch stops at the first failure: uploads already running
//! finish, nothing new starts, and Resume picks up from the failed image.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures::future::{BoxFuture, FutureExt};
use futures::stream::{FuturesUnordered, StreamExt};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tauri::Emitter;

use crate::imports::{
    ActiveImports, DoneMarker, ImportStatus, ImportsState, Sidecar, load_imports_state,
    mark_sidecar_done, parse_sidecar, save_imports_state,
};
use crate::{TokenState, UploadUrlResponse, content_type_for_file, send_with_refresh};

/// Staged slots allocated per request. Small chunks, allocated just ahead of
/// the uploads, keep few slots open at once: an open slot holds up the
/// review queue behind it.
const ALLOCATE_CHUNK: usize = 25;
/// Uploaded staged images committed per request (at most).
const COMMIT_CHUNK: usize = 25;
/// The server's cap on items in one allocate, commit or renew request.
const MAX_ITEMS_PER_REQUEST: usize = 100;
/// The server's cap on slots in one staged cancel request.
const MAX_CANCEL_PER_REQUEST: usize = 500;
/// The server's cap on slots in one direct cancel request.
const MAX_DIRECT_CANCEL_PER_REQUEST: usize = 100;
/// Commit whatever has uploaded at least this often.
const COMMIT_INTERVAL: Duration = Duration::from_secs(2);
/// Staged upload URLs last an hour; renew well before that.
const STAGED_URL_MAX_AGE: Duration = Duration::from_secs(50 * 60);
/// Direct upload URLs last 15 minutes; fetch a new slot well before that.
const DIRECT_URL_MAX_AGE: Duration = Duration::from_secs(12 * 60);
/// How often the coordinator wakes up to check for a pause.
const TICK: Duration = Duration::from_millis(250);

const REVIEW_REQUIRED: &str = "This collection now requires review, so new images must be \
    staged into its pre-collection. Clear this batch and import the folder again: images \
    already imported keep their .done markers, and the rest will be staged for review.";

// ---------------------------------------------------------------------------
// Retries
// ---------------------------------------------------------------------------

/// Waits before each retry of a failed network step: three retries, so up to
/// four attempts in all. Rides out brief network drops and server hiccups.
const RETRY_DELAYS_SECS: [u64; 3] = [1, 5, 15];

/// Why one attempt at a network step failed.
enum StepError {
    /// Worth trying again: a transport error, or a 408/429/5xx response.
    Transient(String),
    /// Trying again won't help (bad request, local file problem, ...).
    Permanent(String),
    /// Object storage refused a presigned upload URL, most likely because it
    /// expired. A fresh URL may succeed.
    UrlExpired(String),
}

/// Why a step didn't succeed after its retries.
enum PairError {
    /// The user paused while we were waiting to retry. The step didn't
    /// happen, so the item stays pending.
    Paused,
    UrlExpired(String),
    Failed(String),
}

fn is_transient_status(status: reqwest::StatusCode) -> bool {
    status.is_server_error()
        || status == reqwest::StatusCode::REQUEST_TIMEOUT
        || status == reqwest::StatusCode::TOO_MANY_REQUESTS
}

/// Turn a non-success response into a `StepError`, classifying by status.
async fn status_error(label: &str, resp: reqwest::Response) -> StepError {
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    if status == reqwest::StatusCode::CONFLICT && body.contains("\"review_required\"") {
        return StepError::Permanent(REVIEW_REQUIRED.to_string());
    }
    let msg = format!("{} {}: {}", label, status, body.trim());
    if is_transient_status(status) {
        StepError::Transient(msg)
    } else {
        StepError::Permanent(msg)
    }
}

/// What `with_retries` needs to report progress and honour pause.
struct RetryContext<'a> {
    app: &'a tauri::AppHandle,
    active: &'a ActiveImports,
    stem: &'a str,
    /// The activity to report again once a retry starts.
    phase: &'static str,
}

/// Run `attempt`, retrying transient failures after each delay in
/// `RETRY_DELAYS_SECS`. A pause during a wait abandons the step.
async fn with_retries<T, F, Fut>(ctx: &RetryContext<'_>, mut attempt: F) -> Result<T, PairError>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, StepError>>,
{
    let mut retry: u32 = 0;
    loop {
        let msg = match attempt().await {
            Ok(v) => return Ok(v),
            Err(StepError::Permanent(m)) => return Err(PairError::Failed(m)),
            Err(StepError::UrlExpired(m)) => return Err(PairError::UrlExpired(m)),
            Err(StepError::Transient(m)) => m,
        };
        let Some(&secs) = RETRY_DELAYS_SECS.get(retry as usize) else {
            return Err(PairError::Failed(format!(
                "{} (gave up after {} retries)",
                msg, retry
            )));
        };
        retry += 1;
        let _ = ctx.app.emit(
            "import-activity",
            ImportActivity {
                stem: ctx.stem.to_string(),
                phase: "retrying",
                error: Some(msg),
                retry: Some(retry),
                max_retries: Some(RETRY_DELAYS_SECS.len() as u32),
                retry_in_secs: Some(secs),
            },
        );
        // Sleep in short slices so a pause takes effect promptly.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(secs);
        loop {
            if ctx.active.paused.load(Ordering::Relaxed) {
                return Err(PairError::Paused);
            }
            let now = tokio::time::Instant::now();
            if now >= deadline {
                break;
            }
            tokio::time::sleep((deadline - now).min(TICK)).await;
        }
        let _ = ctx
            .app
            .emit("import-activity", ImportActivity::new(ctx.stem, ctx.phase));
    }
}

// ---------------------------------------------------------------------------
// Events
// ---------------------------------------------------------------------------

#[derive(Serialize, Clone)]
struct ImportProgress {
    stem: String,
    status: ImportStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    image_id: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pre_image_uuid: Option<String>,
    done: u32,
    total: u32,
}

#[derive(Serialize, Clone)]
struct ImportActivity {
    stem: String,
    /// "uploading", "committing" or "retrying".
    phase: &'static str,
    /// For "retrying": the error that triggered the retry.
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    /// For "retrying": which retry is coming up (1-based).
    #[serde(skip_serializing_if = "Option::is_none")]
    retry: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_retries: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    retry_in_secs: Option<u64>,
}

impl ImportActivity {
    fn new(stem: &str, phase: &'static str) -> Self {
        ImportActivity {
            stem: stem.to_string(),
            phase,
            error: None,
            retry: None,
            max_retries: None,
            retry_in_secs: None,
        }
    }
}

#[derive(Serialize, Clone)]
struct ImportComplete {
    paused: bool,
    /// Stopped on a failure (vs. paused by the user vs. ran to completion).
    stopped_on_error: bool,
}

#[derive(Serialize, Clone)]
struct ImportErrorEvent {
    message: String,
}

// ---------------------------------------------------------------------------
// API calls
// ---------------------------------------------------------------------------

struct Api {
    app: tauri::AppHandle,
    client: reqwest::Client,
    instance_url: String,
    tokens: Arc<Mutex<TokenState>>,
    active: Arc<ActiveImports>,
}

impl Api {
    #[allow(clippy::too_many_arguments)]
    /// Send an authenticated API request, retrying transient failures.
    /// `idempotent` says whether a response that arrived but couldn't be read
    /// may be retried; for a request that changes something, retrying could
    /// make the change twice.
    async fn call<T: DeserializeOwned>(
        &self,
        stem: &str,
        phase: &'static str,
        label: &str,
        method: reqwest::Method,
        path: &str,
        body: Option<&Value>,
        idempotent: bool,
    ) -> Result<T, PairError> {
        let url = &format!("{}{}", self.instance_url, path);
        let method = &method;
        let ctx = RetryContext {
            app: &self.app,
            active: &self.active,
            stem,
            phase,
        };
        with_retries(&ctx, || async move {
            let resp = send_with_refresh(&self.app, &self.instance_url, &self.tokens, |token| {
                let req = self.client.request(method.clone(), url).bearer_auth(token);
                match body {
                    Some(b) => req.json(b),
                    None => req,
                }
            })
            .await
            .map_err(|e| StepError::Transient(format!("{} request failed: {}", label, e)))?;
            if !resp.status().is_success() {
                return Err(status_error(label, resp).await);
            }
            resp.json::<T>().await.map_err(|e| {
                let msg = format!("{} response unreadable: {}", label, e);
                if idempotent {
                    StepError::Transient(msg)
                } else {
                    StepError::Permanent(msg)
                }
            })
        })
        .await
    }
}

/// Cancel staged upload slots, deleting any files uploaded to them, so they
/// stop holding up the review queue.
pub(crate) async fn cancel_staged_slots(
    app: &tauri::AppHandle,
    client: &reqwest::Client,
    instance_url: &str,
    tokens: &Mutex<TokenState>,
    pre_collection_id: u64,
    uuids: &[String],
) -> Result<(), String> {
    let url = format!(
        "{}/api/v2/pre-collections/{}/cancel/",
        instance_url, pre_collection_id
    );
    for chunk in uuids.chunks(MAX_CANCEL_PER_REQUEST) {
        let body = serde_json::json!({ "pre_image_uuids": chunk });
        let resp = send_with_refresh(app, instance_url, tokens, |token| {
            client.post(&url).bearer_auth(token).json(&body)
        })
        .await?;
        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            return Err(format!("cancel {}: {}", status, text.trim()));
        }
    }
    Ok(())
}

#[derive(Deserialize)]
struct SlotsResponse {
    items: Vec<SlotItem>,
}

/// One entry of an allocate, renew or list response.
#[derive(Deserialize)]
struct SlotItem {
    pre_image_uuid: Option<String>,
    upload_url: Option<String>,
    #[serde(default)]
    upload_headers: HashMap<String, String>,
    /// Allocate: why no slot was given.
    skipped: Option<String>,
    /// Renew: why no URL was given.
    status: Option<String>,
}

#[derive(Deserialize)]
struct StagedCommitResponse {
    results: Vec<StagedCommitResult>,
}

#[derive(Deserialize)]
struct StagedCommitResult {
    pre_image_uuid: Option<String>,
    status: String,
    #[serde(default)]
    errors: Option<Value>,
}

#[derive(Deserialize)]
struct DirectCommitResponse {
    image_id: i64,
}

/// The image metadata a sidecar carries, as the commit endpoints take it.
/// Strings the sidecar has as `null` become empty strings, which the server
/// treats as "not provided".
fn metadata_payload(sc: &Sidecar) -> serde_json::Map<String, Value> {
    let v = serde_json::json!({
        "title": sc.title,
        "original_date": sc.original_date,
        "edtf_date": sc.edtf_date,
        "source_url": sc.source_url.clone().unwrap_or_default(),
        "description": sc.description.clone().unwrap_or_default(),
        "creator": sc.creator.clone().unwrap_or_default(),
        "reference_id": sc.reference_id.clone().unwrap_or_default(),
        "license_name": sc.license_name.clone().unwrap_or_default(),
        "rotation": sc.rotation,
        "mirror": sc.mirror,
        "subjects": sc.subjects,
    });
    match v {
        Value::Object(map) => map,
        _ => unreachable!(),
    }
}

// ---------------------------------------------------------------------------
// Upload workers
// ---------------------------------------------------------------------------

/// Where to PUT one file.
struct UploadTarget {
    url: String,
    headers: HashMap<String, String>,
    obtained: Instant,
    /// Direct imports: the slot to commit (or cancel).
    slot_id: Option<String>,
}

enum UploadResult {
    Done,
    Paused,
    UrlExpired(String),
    Failed(String),
}

/// One PUT of the file to its presigned URL.
async fn put_once(
    client: &reqwest::Client,
    url: &str,
    headers: &HashMap<String, String>,
    path: &Path,
) -> Result<(), StepError> {
    // Reopen the file each attempt: a failed PUT has consumed the stream.
    let metadata = tokio::fs::metadata(path)
        .await
        .map_err(|e| StepError::Permanent(format!("stat {}: {}", path.display(), e)))?;
    let file = tokio::fs::File::open(path)
        .await
        .map_err(|e| StepError::Permanent(format!("open {}: {}", path.display(), e)))?;
    let stream = tokio_util::io::ReaderStream::new(file);
    let mut req = client
        .put(url)
        .header("Content-Length", metadata.len())
        .body(reqwest::Body::wrap_stream(stream));
    for (k, v) in headers.iter() {
        req = req.header(k.as_str(), v.as_str());
    }
    let resp = req
        .send()
        .await
        .map_err(|e| StepError::Transient(format!("upload PUT failed: {}", e)))?;
    if resp.status() == reqwest::StatusCode::FORBIDDEN {
        let body = resp.text().await.unwrap_or_default();
        return Err(StepError::UrlExpired(format!(
            "upload refused (403): {}",
            body.trim()
        )));
    }
    if !resp.status().is_success() {
        return Err(status_error("upload PUT", resp).await);
    }
    Ok(())
}

/// Upload item `idx`'s file in the background, with retries.
fn upload_task(
    api: &Api,
    idx: usize,
    stem: String,
    target: &UploadTarget,
    path: PathBuf,
) -> BoxFuture<'static, (usize, UploadResult)> {
    let app = api.app.clone();
    let active = api.active.clone();
    let client = api.client.clone();
    let url = target.url.clone();
    let headers = target.headers.clone();
    async move {
        let _ = app.emit("import-activity", ImportActivity::new(&stem, "uploading"));
        let ctx = RetryContext {
            app: &app,
            active: &active,
            stem: &stem,
            phase: "uploading",
        };
        let (client, url, headers, path) = (&client, &url, &headers, &path);
        let result = match with_retries(&ctx, || put_once(client, url, headers, path)).await {
            Ok(()) => UploadResult::Done,
            Err(PairError::Paused) => UploadResult::Paused,
            Err(PairError::UrlExpired(m)) => UploadResult::UrlExpired(m),
            Err(PairError::Failed(m)) => UploadResult::Failed(m),
        };
        (idx, result)
    }
    .boxed()
}

/// Releases direct imports for commit strictly in folder order: the next
/// image commits only once it's uploaded, however many after it are done.
struct InOrderGate {
    order: Vec<usize>,
    head: usize,
    uploaded: HashSet<usize>,
}

impl InOrderGate {
    fn new(order: Vec<usize>) -> Self {
        InOrderGate {
            order,
            head: 0,
            uploaded: HashSet::new(),
        }
    }

    fn mark_uploaded(&mut self, idx: usize) {
        self.uploaded.insert(idx);
    }

    /// The next image to commit, if its upload has finished.
    fn ready_head(&self) -> Option<usize> {
        self.order
            .get(self.head)
            .copied()
            .filter(|i| self.uploaded.contains(i))
    }

    /// The head was committed; move on to the next image.
    fn advance(&mut self) {
        if let Some(i) = self.order.get(self.head) {
            self.uploaded.remove(i);
            self.head += 1;
        }
    }

    /// How many images have been committed.
    fn committed(&self) -> usize {
        self.head
    }

    fn is_done(&self) -> bool {
        self.head >= self.order.len()
    }
}

// ---------------------------------------------------------------------------
// The coordinator
// ---------------------------------------------------------------------------

struct Run {
    api: Api,
    collection_id: u64,
    state_path: PathBuf,
    state: ImportsState,
    total: u32,
    done: u32,
    /// Start nothing new; finish what's running, then return.
    stopping: bool,
    stopped_on_error: bool,
}

/// The staged run's working sets (item indices throughout).
#[derive(Default)]
struct Staged {
    sidecars: HashMap<usize, Sidecar>,
    targets: HashMap<usize, UploadTarget>,
    /// Allocated, with a fresh URL, waiting for a worker. Folder order.
    queue: VecDeque<usize>,
    /// No slot yet. Folder order.
    to_allocate: VecDeque<usize>,
    /// Uploaded, waiting to be committed.
    commit_buf: Vec<usize>,
    /// Given a fresh URL once already this run, after a refused upload or a
    /// file the server couldn't find. A second time fails the image.
    retried: HashSet<usize>,
}

impl Run {
    fn stem(&self, i: usize) -> String {
        self.state.items[i].stem.clone()
    }

    fn error_event(&self, message: String) {
        let _ = self
            .api
            .app
            .emit("import-error", ImportErrorEvent { message });
    }

    fn halt(&mut self) {
        self.stopping = true;
        self.stopped_on_error = true;
    }

    /// Persist the batch. A failure stops the batch: carrying on could lose
    /// track of slots or imports.
    fn save(&mut self) -> bool {
        match save_imports_state(&self.state_path, &self.state) {
            Ok(()) => true,
            Err(e) => {
                self.error_event(format!(
                    "Couldn't save the import batch's progress: {}. Investigate before resuming.",
                    e
                ));
                self.halt();
                false
            }
        }
    }

    fn progress(&mut self, i: usize) {
        self.done += 1;
        let item = &self.state.items[i];
        let _ = self.api.app.emit(
            "import-progress",
            ImportProgress {
                stem: item.stem.clone(),
                status: item.status.clone(),
                error: item.error.clone(),
                image_id: item.image_id,
                pre_image_uuid: item.pre_image_uuid.clone(),
                done: self.done,
                total: self.total,
            },
        );
    }

    /// Mark item `i` failed and stop the batch. The caller saves.
    fn fail(&mut self, i: usize, msg: String) {
        let item = &mut self.state.items[i];
        item.status = ImportStatus::Failed;
        item.error = Some(msg);
        self.progress(i);
        self.halt();
    }

    /// Item `i` is finished: record it, and rename its sidecar to `.done`.
    fn finish(&mut self, i: usize, marker: DoneMarker) {
        let item = &mut self.state.items[i];
        let (status, what) = match &marker {
            DoneMarker::Imported { image_id } => {
                item.image_id = Some(*image_id);
                (
                    ImportStatus::Committed,
                    format!("imported as #{}", image_id),
                )
            }
            DoneMarker::Staged { .. } => (ImportStatus::Committed, "staged for review".into()),
            DoneMarker::SkippedPreviouslyRejected => (
                ImportStatus::Skipped,
                "skipped as previously discarded".into(),
            ),
        };
        item.status = status;
        item.uploaded = false;
        item.error = None;
        let sidecar_path = PathBuf::from(&item.sidecar_path);
        if let Err(e) = mark_sidecar_done(&sidecar_path, &marker) {
            // The server has it; only the local marker is missing. Keep the
            // status so a resume doesn't upload it again, and stop.
            self.state.items[i].error = Some(format!(
                "{} but the local sidecar couldn't be marked done: {}",
                what, e
            ));
            self.progress(i);
            self.halt();
            return;
        }
        self.progress(i);
    }

    /// Read and parse item `i`'s sidecar fresh from disk: preflight checked
    /// it, but the operator may have edited it since.
    fn load_sidecar(&self, i: usize) -> Result<Sidecar, String> {
        let path = &self.state.items[i].sidecar_path;
        let raw = std::fs::read_to_string(path).map_err(|e| format!("read sidecar: {}", e))?;
        parse_sidecar(&raw)
    }

    fn pending(&self) -> Vec<usize> {
        (0..self.state.items.len())
            .filter(|&i| self.state.items[i].status == ImportStatus::Pending)
            .collect()
    }

    // -- staged ---------------------------------------------------------------

    async fn run_staged(&mut self, pc: u64) {
        let base = format!("/api/v2/pre-collections/{}/", pc);
        let conc = self.state.concurrency.max(1) as usize;
        let mut s = Staged::default();
        if !self.reconcile_staged(&base, pc, &mut s).await {
            return;
        }
        s.to_allocate = self
            .pending()
            .into_iter()
            .filter(|&i| self.state.items[i].pre_image_uuid.is_none())
            .collect();

        let mut in_flight = FuturesUnordered::new();
        let mut last_flush = Instant::now();
        loop {
            if self.api.active.paused.load(Ordering::Relaxed) {
                self.stopping = true;
            }
            if !self.stopping {
                // Allocate a little ahead of the uploads, in folder order.
                while s.queue.len() < 2 * conc && !s.to_allocate.is_empty() && !self.stopping {
                    let n = ALLOCATE_CHUNK.min(s.to_allocate.len());
                    let chunk: Vec<usize> = s.to_allocate.drain(..n).collect();
                    self.allocate(&base, chunk, &mut s).await;
                }
                while in_flight.len() < conc && !self.stopping {
                    let Some(i) = s.queue.pop_front() else { break };
                    let stale = s
                        .targets
                        .get(&i)
                        .is_none_or(|t| t.obtained.elapsed() > STAGED_URL_MAX_AGE);
                    if stale {
                        s.queue.push_front(i);
                        let batch: Vec<usize> = s
                            .queue
                            .iter()
                            .take(MAX_ITEMS_PER_REQUEST)
                            .copied()
                            .collect();
                        self.renew(&base, &batch, &mut s).await;
                        continue;
                    }
                    let stem = self.stem(i);
                    let path = PathBuf::from(&self.state.items[i].image_path);
                    in_flight.push(upload_task(&self.api, i, stem, &s.targets[&i], path));
                }
            }

            let flush = !s.commit_buf.is_empty()
                && (s.commit_buf.len() >= COMMIT_CHUNK
                    || in_flight.is_empty()
                    || last_flush.elapsed() >= COMMIT_INTERVAL);
            if flush {
                self.commit_staged(&base, pc, &mut s).await;
                last_flush = Instant::now();
            }

            let nothing_left = s.queue.is_empty() && s.to_allocate.is_empty();
            if in_flight.is_empty() && s.commit_buf.is_empty() && (self.stopping || nothing_left) {
                break;
            }
            tokio::select! {
                Some((i, result)) = in_flight.next(), if !in_flight.is_empty() => {
                    self.on_staged_upload(&base, i, result, &mut s).await;
                }
                _ = tokio::time::sleep(TICK) => {}
            }
        }
        // Slots allocated but not uploaded are kept: they hold these images'
        // places in the review queue for the next resume.
    }

    /// Before (re)starting: cancel open slots this batch never recorded (left
    /// by a crash between allocating and saving), and pick up where the
    /// recorded ones left off.
    async fn reconcile_staged(&mut self, base: &str, pc: u64, s: &mut Staged) -> bool {
        let first = self
            .pending()
            .first()
            .map(|&i| self.stem(i))
            .unwrap_or_default();
        let open: SlotsResponse = match self
            .api
            .call(
                &first,
                "uploading",
                "list open slots",
                reqwest::Method::GET,
                &format!("{}uploads/", base),
                None,
                true,
            )
            .await
        {
            Ok(r) => r,
            Err(e) => return self.stop_for(e, "Couldn't check the batch's open upload slots"),
        };
        let known: HashSet<&str> = self
            .state
            .items
            .iter()
            .filter_map(|i| i.pre_image_uuid.as_deref())
            .collect();
        let unknown: Vec<String> = open
            .items
            .into_iter()
            .filter_map(|slot| slot.pre_image_uuid)
            .filter(|uuid| !known.contains(uuid.as_str()))
            .collect();
        if !unknown.is_empty()
            && let Err(e) = cancel_staged_slots(
                &self.api.app,
                &self.api.client,
                &self.api.instance_url,
                &self.api.tokens,
                pc,
                &unknown,
            )
            .await
        {
            self.error_event(format!(
                "Couldn't cancel {} upload slot(s) left over from an earlier run: {}",
                unknown.len(),
                e
            ));
            self.halt();
            return false;
        }

        let mut to_renew = Vec::new();
        for i in self.pending() {
            if self.state.items[i].pre_image_uuid.is_none() {
                continue;
            }
            match self.load_sidecar(i) {
                Ok(sc) => {
                    s.sidecars.insert(i, sc);
                }
                Err(e) => {
                    self.fail(i, e);
                    self.save();
                    return false;
                }
            }
            if self.state.items[i].uploaded {
                s.commit_buf.push(i);
            } else {
                to_renew.push(i);
            }
        }
        for chunk in to_renew.chunks(MAX_ITEMS_PER_REQUEST) {
            s.queue.extend(chunk.iter().copied());
            self.renew(base, chunk, s).await;
            if self.stopping {
                return false;
            }
        }
        true
    }

    /// Report a failed step that isn't any one image's fault, and stop.
    fn stop_for(&mut self, e: PairError, what: &str) -> bool {
        match e {
            PairError::Paused => self.stopping = true,
            PairError::Failed(m) | PairError::UrlExpired(m) => {
                self.error_event(format!("{}: {}", what, m));
                self.halt();
            }
        }
        false
    }

    /// Allocate slots for `chunk`, in order, and save them straight away.
    async fn allocate(&mut self, base: &str, chunk: Vec<usize>, s: &mut Staged) {
        let mut body_items = Vec::with_capacity(chunk.len());
        for &i in &chunk {
            let sc = match self.load_sidecar(i) {
                Ok(sc) => sc,
                Err(e) => {
                    self.fail(i, e);
                    self.save();
                    return;
                }
            };
            body_items.push(serde_json::json!({
                "content_type": content_type_for_file(Path::new(&self.state.items[i].image_path)),
                "reference_id": sc.reference_id.clone().unwrap_or_default(),
                "source_url": sc.source_url.clone().unwrap_or_default(),
            }));
            s.sidecars.insert(i, sc);
        }
        let body = serde_json::json!({ "items": body_items });
        let stem = self.stem(chunk[0]);
        let resp: SlotsResponse = match self
            .api
            .call(
                &stem,
                "uploading",
                "allocate slots",
                reqwest::Method::POST,
                &format!("{}uploads/", base),
                Some(&body),
                false,
            )
            .await
        {
            Ok(r) => r,
            Err(PairError::Paused) => {
                self.stopping = true;
                return;
            }
            Err(PairError::Failed(m) | PairError::UrlExpired(m)) => {
                self.fail(chunk[0], m);
                self.save();
                return;
            }
        };
        if resp.items.len() != chunk.len() {
            self.error_event(format!(
                "The server returned {} slots for {} images.",
                resp.items.len(),
                chunk.len()
            ));
            self.halt();
            return;
        }
        for (&i, slot) in chunk.iter().zip(resp.items) {
            if slot.skipped.is_some() {
                self.finish(i, DoneMarker::SkippedPreviouslyRejected);
                continue;
            }
            let (Some(uuid), Some(url)) = (slot.pre_image_uuid, slot.upload_url) else {
                self.fail(
                    i,
                    "The server returned a slot without an upload URL.".into(),
                );
                continue;
            };
            self.state.items[i].pre_image_uuid = Some(uuid);
            s.targets.insert(
                i,
                UploadTarget {
                    url,
                    headers: slot.upload_headers,
                    obtained: Instant::now(),
                    slot_id: None,
                },
            );
            s.queue.push_back(i);
        }
        // Saved at once: a slot nobody remembers holds up the review queue.
        self.save();
    }

    /// Get fresh upload URLs for `idxs`. Images whose slot is gone go back to
    /// be allocated again, at the end of the review queue.
    async fn renew(&mut self, base: &str, idxs: &[usize], s: &mut Staged) {
        let uuids: Vec<String> = idxs
            .iter()
            .filter_map(|&i| self.state.items[i].pre_image_uuid.clone())
            .collect();
        if uuids.is_empty() {
            return;
        }
        let body = serde_json::json!({ "pre_image_uuids": uuids });
        let stem = self.stem(idxs[0]);
        let resp: SlotsResponse = match self
            .api
            .call(
                &stem,
                "uploading",
                "renew slots",
                reqwest::Method::POST,
                &format!("{}uploads/renew/", base),
                Some(&body),
                true,
            )
            .await
        {
            Ok(r) => r,
            Err(e) => {
                self.stop_for(e, "Couldn't renew upload slots");
                return;
            }
        };
        let by_uuid: HashMap<String, usize> = idxs
            .iter()
            .filter_map(|&i| self.state.items[i].pre_image_uuid.clone().map(|u| (u, i)))
            .collect();
        let mut answered: HashSet<usize> = HashSet::new();
        for slot in resp.items {
            let Some(&i) = slot.pre_image_uuid.as_ref().and_then(|u| by_uuid.get(u)) else {
                continue;
            };
            answered.insert(i);
            if let Some(url) = slot.upload_url {
                s.targets.insert(
                    i,
                    UploadTarget {
                        url,
                        headers: slot.upload_headers,
                        obtained: Instant::now(),
                        slot_id: None,
                    },
                );
                continue;
            }
            s.targets.remove(&i);
            match slot.status.as_deref() {
                Some("already_committed") => {
                    let marker = self.staged_marker(i);
                    self.finish(i, marker);
                }
                _ => self.lose_slot(i, s),
            }
        }
        // A slot the server didn't mention can't be uploaded to either.
        for &i in by_uuid.values() {
            if !answered.contains(&i) {
                s.targets.remove(&i);
                self.lose_slot(i, s);
            }
        }
        s.queue.retain(|j| s.targets.contains_key(j));
        self.save();
    }

    fn staged_marker(&self, i: usize) -> DoneMarker {
        DoneMarker::Staged {
            pre_collection_id: self.state.pre_collection_id.unwrap_or_default(),
            pre_image_uuid: self.state.items[i]
                .pre_image_uuid
                .clone()
                .unwrap_or_default(),
        }
    }

    /// Item `i`'s slot no longer exists (it expired). Allocate it again; if
    /// images after it already have slots, it now lands after them, so say so.
    fn lose_slot(&mut self, i: usize, s: &mut Staged) {
        let overtaken = self.state.items[i + 1..]
            .iter()
            .any(|later| later.pre_image_uuid.is_some() || later.status == ImportStatus::Committed);
        let item = &mut self.state.items[i];
        item.pre_image_uuid = None;
        item.uploaded = false;
        if overtaken {
            let stem = item.stem.clone();
            self.state.warnings.push(format!(
                "{}: its upload slot expired, so it was staged again at the end of the review \
                 queue, after images that follow it in the folder.",
                stem
            ));
        }
        let pos = s
            .to_allocate
            .iter()
            .position(|&j| j > i)
            .unwrap_or(s.to_allocate.len());
        s.to_allocate.insert(pos, i);
    }

    async fn on_staged_upload(
        &mut self,
        base: &str,
        i: usize,
        result: UploadResult,
        s: &mut Staged,
    ) {
        match result {
            UploadResult::Done => {
                s.targets.remove(&i);
                self.state.items[i].uploaded = true;
                s.commit_buf.push(i);
            }
            UploadResult::Paused => self.stopping = true,
            UploadResult::UrlExpired(m) => {
                if s.retried.insert(i) {
                    self.renew(base, &[i], s).await;
                    if s.targets.contains_key(&i) {
                        s.queue.push_front(i);
                    }
                } else {
                    self.fail(i, m);
                    self.save();
                }
            }
            UploadResult::Failed(m) => {
                self.fail(i, m);
                self.save();
            }
        }
    }

    /// Commit uploaded images' metadata, making them ready for review.
    async fn commit_staged(&mut self, base: &str, pc: u64, s: &mut Staged) {
        let n = s.commit_buf.len().min(MAX_ITEMS_PER_REQUEST);
        let batch: Vec<usize> = s.commit_buf.drain(..n).collect();
        let mut by_uuid: HashMap<String, usize> = HashMap::new();
        let mut items = Vec::with_capacity(batch.len());
        for &i in &batch {
            let Some(uuid) = self.state.items[i].pre_image_uuid.clone() else {
                continue;
            };
            let Some(sc) = s.sidecars.get(&i) else {
                continue;
            };
            let mut payload = metadata_payload(sc);
            payload.insert("pre_image_uuid".into(), Value::String(uuid.clone()));
            items.push(Value::Object(payload));
            by_uuid.insert(uuid, i);
            let _ = self.api.app.emit(
                "import-activity",
                ImportActivity::new(&self.stem(i), "committing"),
            );
        }
        if items.is_empty() {
            return;
        }
        let body = serde_json::json!({ "items": items });
        let stem = self.stem(batch[0]);
        let resp: StagedCommitResponse = match self
            .api
            .call(
                &stem,
                "committing",
                "commit",
                reqwest::Method::POST,
                &format!("{}commit/", base),
                Some(&body),
                true,
            )
            .await
        {
            Ok(r) => r,
            Err(PairError::Paused) => {
                // Their uploads are recorded; the next resume commits them.
                self.stopping = true;
                self.save();
                return;
            }
            Err(PairError::Failed(m) | PairError::UrlExpired(m)) => {
                self.fail(batch[0], m);
                self.save();
                return;
            }
        };
        for result in resp.results {
            let Some(&i) = result.pre_image_uuid.as_ref().and_then(|u| by_uuid.get(u)) else {
                continue;
            };
            match result.status.as_str() {
                "ready" | "already_committed" => {
                    let marker = DoneMarker::Staged {
                        pre_collection_id: pc,
                        pre_image_uuid: self.state.items[i]
                            .pre_image_uuid
                            .clone()
                            .unwrap_or_default(),
                    };
                    self.finish(i, marker);
                }
                "previously_rejected" => self.finish(i, DoneMarker::SkippedPreviouslyRejected),
                "not_uploaded" => {
                    self.state.items[i].uploaded = false;
                    if s.retried.insert(i) {
                        self.renew(base, &[i], s).await;
                        if s.targets.contains_key(&i) {
                            s.queue.push_front(i);
                        }
                    } else {
                        self.fail(
                            i,
                            "The server can't find this image's uploaded file.".into(),
                        );
                    }
                }
                "invalid" => {
                    let errors = result.errors.map(|e| e.to_string()).unwrap_or_default();
                    self.fail(i, format!("The server rejected the metadata: {}", errors));
                }
                "not_found" => {
                    // The slot expired or was cancelled; its file went with it.
                    self.lose_slot(i, s);
                }
                other => self.fail(i, format!("Unexpected commit result `{}`.", other)),
            }
        }
        self.save();
    }

    // -- direct ---------------------------------------------------------------

    async fn run_direct(&mut self) {
        let conc = self.state.concurrency.max(1) as usize;
        let order = self.pending();
        let mut gate = InOrderGate::new(order.clone());
        let mut next_fetch = 0usize;
        let mut sidecars: HashMap<usize, Sidecar> = HashMap::new();
        let mut targets: HashMap<usize, UploadTarget> = HashMap::new();
        let mut queue: VecDeque<usize> = VecDeque::new();
        let mut refetched: HashSet<usize> = HashSet::new();
        // Slots replaced by fresh ones; cancelled at the end.
        let mut abandoned: Vec<String> = Vec::new();
        let mut in_flight = FuturesUnordered::new();
        let mut commit_blocked = false;

        loop {
            if self.api.active.paused.load(Ordering::Relaxed) {
                self.stopping = true;
            }
            if !self.stopping {
                // Fetch slots a little ahead of the next commit.
                while next_fetch < order.len()
                    && next_fetch - gate.committed() < 2 * conc
                    && !self.stopping
                {
                    let i = order[next_fetch];
                    match self.load_sidecar(i) {
                        Ok(sc) => {
                            sidecars.insert(i, sc);
                        }
                        Err(e) => {
                            self.fail(i, e);
                            self.save();
                            break;
                        }
                    }
                    let Some(target) = self.fetch_direct_slot(i).await else {
                        break;
                    };
                    targets.insert(i, target);
                    queue.push_back(i);
                    next_fetch += 1;
                }
                while in_flight.len() < conc && !self.stopping {
                    let Some(i) = queue.pop_front() else { break };
                    if targets[&i].obtained.elapsed() > DIRECT_URL_MAX_AGE {
                        let Some(fresh) = self.fetch_direct_slot(i).await else {
                            queue.push_front(i);
                            break;
                        };
                        if let Some(old) = targets.insert(i, fresh).and_then(|t| t.slot_id) {
                            abandoned.push(old);
                        }
                    }
                    let stem = self.stem(i);
                    let path = PathBuf::from(&self.state.items[i].image_path);
                    in_flight.push(upload_task(&self.api, i, stem, &targets[&i], path));
                }
            }

            // Commit strictly in folder order: image ids follow commit order.
            while !commit_blocked {
                let Some(i) = gate.ready_head() else { break };
                let slot_id = targets
                    .get(&i)
                    .and_then(|t| t.slot_id.clone())
                    .unwrap_or_default();
                match self.commit_direct(i, &slot_id, &sidecars[&i]).await {
                    Ok(image_id) => {
                        targets.remove(&i);
                        gate.advance();
                        self.finish(i, DoneMarker::Imported { image_id });
                        self.save();
                    }
                    Err(PairError::Paused) => {
                        self.stopping = true;
                        commit_blocked = true;
                    }
                    Err(PairError::Failed(m) | PairError::UrlExpired(m)) => {
                        self.fail(i, m);
                        self.save();
                        commit_blocked = true;
                    }
                }
            }

            if in_flight.is_empty() && (self.stopping || gate.is_done()) {
                // Slots fetched for images that weren't committed would only
                // sit until the server reaps them; release them now.
                abandoned.extend(targets.values().filter_map(|t| t.slot_id.clone()));
                self.cancel_direct_slots(&abandoned).await;
                break;
            }
            tokio::select! {
                Some((i, result)) = in_flight.next(), if !in_flight.is_empty() => {
                    match result {
                        UploadResult::Done => gate.mark_uploaded(i),
                        UploadResult::Paused => self.stopping = true,
                        UploadResult::UrlExpired(m) => {
                            if refetched.insert(i) {
                                if let Some(fresh) = self.fetch_direct_slot(i).await {
                                    if let Some(old) = targets.insert(i, fresh).and_then(|t| t.slot_id) {
                                        abandoned.push(old);
                                    }
                                    queue.push_front(i);
                                }
                            } else {
                                self.fail(i, m);
                                self.save();
                            }
                        }
                        UploadResult::Failed(m) => {
                            self.fail(i, m);
                            self.save();
                        }
                    }
                }
                _ = tokio::time::sleep(TICK) => {}
            }
        }
    }

    /// Get a direct-import upload slot for item `i`.
    async fn fetch_direct_slot(&mut self, i: usize) -> Option<UploadTarget> {
        let mime = content_type_for_file(Path::new(&self.state.items[i].image_path));
        let path = format!(
            "/api/v2/import/upload-url/?collection={}&content_type={}",
            self.collection_id,
            urlencoding::encode(mime)
        );
        let stem = self.stem(i);
        match self
            .api
            .call::<UploadUrlResponse>(
                &stem,
                "uploading",
                "upload-url",
                reqwest::Method::GET,
                &path,
                None,
                true,
            )
            .await
        {
            Ok(r) => Some(UploadTarget {
                url: r.upload_url,
                headers: r.upload_headers,
                obtained: Instant::now(),
                slot_id: Some(r.slot_id),
            }),
            Err(PairError::Paused) => {
                self.stopping = true;
                None
            }
            Err(PairError::Failed(m) | PairError::UrlExpired(m)) => {
                self.fail(i, m);
                self.save();
                None
            }
        }
    }

    async fn commit_direct(&self, i: usize, slot_id: &str, sc: &Sidecar) -> Result<i64, PairError> {
        let stem = self.stem(i);
        let _ = self
            .api
            .app
            .emit("import-activity", ImportActivity::new(&stem, "committing"));
        let mut payload = metadata_payload(sc);
        payload.insert("slot_id".into(), Value::String(slot_id.to_string()));
        let body = Value::Object(payload);
        // Not idempotent: a commit that went through but whose response was
        // lost must not be repeated, or the image would be created twice.
        self.api
            .call::<DirectCommitResponse>(
                &stem,
                "committing",
                "commit",
                reqwest::Method::POST,
                "/api/v2/import/commit/",
                Some(&body),
                false,
            )
            .await
            .map(|r| r.image_id)
    }

    /// Best effort: slots left unused are reaped by the server in a day anyway.
    async fn cancel_direct_slots(&self, slot_ids: &[String]) {
        let url = format!("{}/api/v2/import/cancel/", self.api.instance_url);
        for chunk in slot_ids.chunks(MAX_DIRECT_CANCEL_PER_REQUEST) {
            let body = serde_json::json!({ "slot_ids": chunk });
            let _ = send_with_refresh(
                &self.api.app,
                &self.api.instance_url,
                &self.api.tokens,
                |token| self.api.client.post(&url).bearer_auth(token).json(&body),
            )
            .await;
        }
    }
}

/// Run the batch saved at `state_path` until it finishes, fails or is paused.
pub(crate) async fn run(
    app: tauri::AppHandle,
    state_path: PathBuf,
    active: Arc<ActiveImports>,
    instance_url: String,
    tokens: Arc<Mutex<TokenState>>,
    collection_id: u64,
) {
    let client = reqwest::Client::builder()
        .build()
        .expect("failed to build reqwest client");
    let state = load_imports_state(&state_path);
    let total = state
        .items
        .iter()
        .filter(|i| i.status == ImportStatus::Pending)
        .count() as u32;
    let mut run = Run {
        api: Api {
            app: app.clone(),
            client,
            instance_url,
            tokens,
            active: active.clone(),
        },
        collection_id,
        state_path,
        state,
        total,
        done: 0,
        stopping: false,
        stopped_on_error: false,
    };
    match run.state.pre_collection_id {
        Some(pc) => run.run_staged(pc).await,
        None => run.run_direct().await,
    }
    let _ = save_imports_state(&run.state_path, &run.state);
    let _ = app.emit(
        "import-complete",
        ImportComplete {
            paused: active.paused.load(Ordering::Relaxed),
            stopped_on_error: run.stopped_on_error,
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gate_commits_in_folder_order_whatever_order_uploads_finish() {
        let mut gate = InOrderGate::new(vec![10, 11, 12, 13]);
        gate.mark_uploaded(12);
        gate.mark_uploaded(11);
        assert_eq!(gate.ready_head(), None, "10 isn't uploaded yet");

        gate.mark_uploaded(10);
        let mut committed = Vec::new();
        while let Some(i) = gate.ready_head() {
            committed.push(i);
            gate.advance();
        }
        assert_eq!(committed, vec![10, 11, 12]);
        assert_eq!(gate.committed(), 3);
        assert!(!gate.is_done());

        gate.mark_uploaded(13);
        assert_eq!(gate.ready_head(), Some(13));
        gate.advance();
        assert!(gate.is_done());
        assert_eq!(gate.ready_head(), None);
    }

    #[test]
    fn gate_stops_at_an_image_that_never_uploads() {
        // 1 failed: 2 and 3 are uploaded but must not be committed ahead of it.
        let mut gate = InOrderGate::new(vec![0, 1, 2, 3]);
        for i in [0, 2, 3] {
            gate.mark_uploaded(i);
        }
        assert_eq!(gate.ready_head(), Some(0));
        gate.advance();
        assert_eq!(gate.ready_head(), None);
        assert_eq!(gate.committed(), 1);
    }

    #[test]
    fn metadata_payload_blanks_null_strings() {
        let sc = Sidecar {
            filename: "000001.jpg".into(),
            title: "Main St".into(),
            original_date: "1950".into(),
            edtf_date: "1950".into(),
            source_url: None,
            description: Some("A street".into()),
            creator: None,
            reference_id: Some("R-1".into()),
            license_name: None,
            rotation: 90,
            mirror: "none".into(),
            subjects: vec!["Q1".into()],
        };
        let p = metadata_payload(&sc);
        assert_eq!(p["title"], "Main St");
        assert_eq!(p["source_url"], "");
        assert_eq!(p["reference_id"], "R-1");
        assert_eq!(p["rotation"], 90);
        assert_eq!(p["subjects"], serde_json::json!(["Q1"]));
        assert!(!p.contains_key("filename"));
    }
}
