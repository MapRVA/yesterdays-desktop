use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tauri::Manager;

use crate::{collection_dir, import_pipeline, TokenState};

const IMAGE_EXTENSIONS: &[&str] = &["jpg", "jpeg", "tif", "tiff", "png", "webp"];
const SIDECAR_FIELDS: &[&str] = &[
    "filename",
    "title",
    "original_date",
    "edtf_date",
    "source_url",
    "description",
    "creator",
    "reference_id",
    "license_name",
    "rotation",
    "mirror",
    "subjects",
];

/// File names that may appear in an import folder without being part of it.
/// macOS Finder drops a `.DS_Store` into any folder it has displayed, so
/// treating it as a stray file would make preflight fail for most Mac users.
pub(crate) const IGNORED_FILE_NAMES: &[&str] = &[".DS_Store"];

pub(crate) fn is_ignored_file_name(name: &str) -> bool {
    IGNORED_FILE_NAMES.contains(&name)
}

// ---------------------------------------------------------------------------
// Sidecar schema
// ---------------------------------------------------------------------------

/// Parsed, validated sidecar — the canonical form the dispatcher works with.
#[derive(Clone, Debug, Serialize)]
pub struct Sidecar {
    pub filename: String,
    pub title: String,
    pub original_date: String,
    pub edtf_date: String,
    pub source_url: Option<String>,
    pub description: Option<String>,
    pub creator: Option<String>,
    pub reference_id: Option<String>,
    pub license_name: Option<String>,
    pub rotation: i64,
    pub mirror: String,
    /// Subject slugs to tag, in order. Absent in the sidecar means none.
    pub subjects: Vec<String>,
}

fn require_present<'a>(
    map: &'a serde_json::Map<String, Value>,
    key: &str,
) -> Result<&'a Value, String> {
    map.get(key)
        .ok_or_else(|| format!("missing required field `{}`", key))
}

fn read_string_required(
    map: &serde_json::Map<String, Value>,
    key: &str,
) -> Result<String, String> {
    let v = require_present(map, key)?;
    match v {
        Value::String(s) if !s.is_empty() => Ok(s.clone()),
        Value::String(_) => Err(format!("`{}` must be a non-empty string", key)),
        Value::Null => Err(format!("`{}` cannot be null", key)),
        _ => Err(format!("`{}` must be a string", key)),
    }
}

fn read_string_or_null(
    map: &serde_json::Map<String, Value>,
    key: &str,
) -> Result<Option<String>, String> {
    let v = require_present(map, key)?;
    match v {
        Value::String(s) => Ok(Some(s.clone())),
        Value::Null => Ok(None),
        _ => Err(format!("`{}` must be a string or null", key)),
    }
}

fn read_rotation(map: &serde_json::Map<String, Value>) -> Result<i64, String> {
    let v = require_present(map, "rotation")?;
    let n = v
        .as_i64()
        .ok_or_else(|| "`rotation` must be an integer".to_string())?;
    if matches!(n, 0 | 90 | 180 | 270) {
        Ok(n)
    } else {
        Err(format!("`rotation` must be 0, 90, 180, or 270 (got {})", n))
    }
}

fn read_mirror(map: &serde_json::Map<String, Value>) -> Result<String, String> {
    let v = require_present(map, "mirror")?;
    match v {
        Value::String(s) if matches!(s.as_str(), "none" | "h" | "v") => Ok(s.clone()),
        Value::String(other) => Err(format!(
            "`mirror` must be \"none\", \"h\", or \"v\" (got \"{}\")",
            other
        )),
        _ => Err("`mirror` must be a string".to_string()),
    }
}

/// Read the optional `subjects` list of subject slugs. An absent key or an
/// explicit `null` both mean "no subjects" (`[]`), so sidecars written before
/// subject support stay valid. When present it must be an array of strings;
/// whether each slug actually *exists* is checked later against the server's
/// set, not here.
fn read_subjects(map: &serde_json::Map<String, Value>) -> Result<Vec<String>, String> {
    match map.get("subjects") {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => {
            let mut slugs = Vec::with_capacity(items.len());
            for item in items {
                match item {
                    Value::String(s) => slugs.push(s.clone()),
                    _ => return Err("`subjects` must be an array of strings".to_string()),
                }
            }
            Ok(slugs)
        }
        Some(_) => Err("`subjects` must be an array of strings or null".to_string()),
    }
}

/// Parse a sidecar JSON blob into a [`Sidecar`], rejecting unknown keys,
/// missing keys, and wrong-typed values. Returns the first error encountered.
pub(crate) fn parse_sidecar(raw: &str) -> Result<Sidecar, String> {
    let value: Value =
        serde_json::from_str(raw).map_err(|e| format!("invalid JSON: {}", e))?;
    let map = match value {
        Value::Object(m) => m,
        _ => return Err("sidecar must be a JSON object".to_string()),
    };

    let allowed: HashSet<&str> = SIDECAR_FIELDS.iter().copied().collect();
    let mut unknown: Vec<String> = map
        .keys()
        .filter(|k| !allowed.contains(k.as_str()))
        .cloned()
        .collect();
    unknown.sort();
    if let Some(first) = unknown.first() {
        return Err(format!("unknown field `{}`", first));
    }

    Ok(Sidecar {
        filename: read_string_required(&map, "filename")?,
        title: read_string_required(&map, "title")?,
        original_date: read_string_required(&map, "original_date")?,
        edtf_date: read_string_required(&map, "edtf_date")?,
        source_url: read_string_or_null(&map, "source_url")?,
        description: read_string_or_null(&map, "description")?,
        creator: read_string_or_null(&map, "creator")?,
        reference_id: read_string_or_null(&map, "reference_id")?,
        license_name: read_string_or_null(&map, "license_name")?,
        rotation: read_rotation(&map)?,
        mirror: read_mirror(&map)?,
        subjects: read_subjects(&map)?,
    })
}

// ---------------------------------------------------------------------------
// Pre-flight
// ---------------------------------------------------------------------------

#[derive(Serialize)]
pub struct PreflightPair {
    pub stem: String,
    pub sidecar_path: String,
    pub image_path: String,
    pub sidecar: Sidecar,
}

#[derive(Serialize)]
pub struct CompletedPair {
    pub stem: String,
    pub done_path: String,
    /// Set for a pair imported directly.
    pub image_id: Option<i64>,
    /// Committed to a pre-collection for review.
    pub staged: bool,
    /// Not uploaded: a reviewer discarded this image before.
    pub skipped: bool,
}

#[derive(Serialize)]
pub struct PreflightError {
    /// File or stem the error relates to (e.g. "000003.json"), or "folder"
    /// for whole-folder issues.
    pub source: String,
    pub message: String,
}

#[derive(Serialize)]
pub struct PreflightResult {
    pub folder: String,
    pub pending: Vec<PreflightPair>,
    pub completed: Vec<CompletedPair>,
    pub errors: Vec<PreflightError>,
    pub license_names: Vec<String>,
}

#[derive(Deserialize)]
struct LicensesItem {
    name: String,
}

/// Fetch the server's recognized license names so the client can validate
/// every sidecar's `license_name` before any upload.
async fn fetch_license_names(
    client: &reqwest::Client,
    instance_url: &str,
    access_token: &str,
) -> Result<Vec<String>, String> {
    let resp = client
        .get(format!("{}/api/v2/licenses/", instance_url))
        .bearer_auth(access_token)
        .send()
        .await
        .map_err(|e| format!("licenses request failed: {}", e))?;
    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        return Err(format!("licenses {}: {}", status, body.trim()));
    }
    let items: Vec<LicensesItem> = resp
        .json()
        .await
        .map_err(|e| format!("licenses parse failed: {}", e))?;
    Ok(items.into_iter().map(|i| i.name).collect())
}

/// Scan `folder` for paired sidecars and image files, validating numbering,
/// schema, and license names. Returns the pairs ready to import, the
/// already-committed pairs, and a list of any blocking errors.
pub async fn preflight_folder(
    folder: &Path,
    instance_url: &str,
    access_token: &str,
) -> Result<PreflightResult, String> {
    let mut errors: Vec<PreflightError> = Vec::new();

    if !folder.is_dir() {
        return Err(format!(
            "Folder does not exist or is not a directory: {}",
            folder.display()
        ));
    }

    // Gather entries by stem.
    #[derive(Default)]
    struct Entry {
        sidecar: Option<PathBuf>,
        done: Option<PathBuf>,
        image: Option<PathBuf>,
        // Files that *look like* candidates but failed the rules (e.g. .json
        // with bad stem, or extra image extensions). Surfaced as errors.
        strays: Vec<PathBuf>,
    }

    let mut entries: HashMap<String, Entry> = HashMap::new();
    let read_dir = std::fs::read_dir(folder)
        .map_err(|e| format!("read {}: {}", folder.display(), e))?;

    for entry in read_dir {
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                errors.push(PreflightError {
                    source: "folder".into(),
                    message: format!("directory entry error: {}", e),
                });
                continue;
            }
        };
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let name = match path.file_name().and_then(|n| n.to_str()) {
            Some(n) => n.to_string(),
            None => continue,
        };
        if is_ignored_file_name(&name) {
            continue;
        }

        // Sidecar: NNNNNN.json
        // Done sidecar: NNNNNN.json.done
        // Image: NNNNNN.{ext}
        if let Some(stem) = name.strip_suffix(".json.done") {
            if !is_six_digits(stem) {
                errors.push(PreflightError {
                    source: name.clone(),
                    message: "stem must be six digits".into(),
                });
                continue;
            }
            entries
                .entry(stem.to_string())
                .or_default()
                .done
                .replace(path.clone());
        } else if let Some(stem) = name.strip_suffix(".json") {
            if !is_six_digits(stem) {
                errors.push(PreflightError {
                    source: name.clone(),
                    message: "stem must be six digits".into(),
                });
                continue;
            }
            entries
                .entry(stem.to_string())
                .or_default()
                .sidecar
                .replace(path.clone());
        } else if let Some(dot) = name.rfind('.') {
            let (stem, ext) = name.split_at(dot);
            let ext = ext.trim_start_matches('.').to_lowercase();
            if !IMAGE_EXTENSIONS.contains(&ext.as_str()) {
                errors.push(PreflightError {
                    source: name.clone(),
                    message: format!(
                        "unrecognized file extension `.{}` (allowed: {})",
                        ext,
                        IMAGE_EXTENSIONS.join(", ")
                    ),
                });
                continue;
            }
            if !is_six_digits(stem) {
                errors.push(PreflightError {
                    source: name.clone(),
                    message: "stem must be six digits".into(),
                });
                continue;
            }
            let e = entries.entry(stem.to_string()).or_default();
            if e.image.is_some() {
                e.strays.push(path.clone());
            } else {
                e.image.replace(path.clone());
            }
        } else {
            errors.push(PreflightError {
                source: name.clone(),
                message: "file has no extension".into(),
            });
        }
    }

    // Drain stray duplicate images into errors.
    for (stem, entry) in entries.iter() {
        for stray in entry.strays.iter() {
            errors.push(PreflightError {
                source: stray
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or(stem)
                    .to_string(),
                message: format!(
                    "duplicate image file for stem `{}` (only one image per stem)",
                    stem
                ),
            });
        }
    }

    // Strict contiguous numbering check.
    let mut all_stems: Vec<&String> = entries.keys().collect();
    all_stems.sort();
    if !all_stems.is_empty() {
        let total = all_stems.len();
        for (i, stem) in all_stems.iter().enumerate() {
            let expected = format!("{:06}", i + 1);
            if stem.as_str() != expected {
                errors.push(PreflightError {
                    source: "folder".into(),
                    message: format!(
                        "numbering must be contiguous 000001..{:06}; expected `{}` at position {}, found `{}`",
                        total,
                        expected,
                        i + 1,
                        stem
                    ),
                });
                break;
            }
        }
    }

    // Pair-level checks (each stem's two files match) + parse + license validate.
    // We collect both pending and completed pairs; only pending ones need
    // sidecar parsing.
    let mut pending: Vec<PreflightPair> = Vec::new();
    let mut completed: Vec<CompletedPair> = Vec::new();

    // Fetch license set only if we have at least one pending pair, so a folder
    // of all `.done` pairs (resuming after success) doesn't need a network
    // round-trip.
    let needs_licenses = entries
        .iter()
        .any(|(_, e)| e.sidecar.is_some() && e.image.is_some());
    let licenses: HashSet<String> = if needs_licenses {
        let client = reqwest::Client::new();
        match fetch_license_names(&client, instance_url, access_token).await {
            Ok(names) => names.into_iter().collect(),
            Err(e) => {
                errors.push(PreflightError {
                    source: "server".into(),
                    message: format!("could not fetch license list: {}", e),
                });
                HashSet::new()
            }
        }
    } else {
        HashSet::new()
    };
    let licenses_lower: HashSet<String> = licenses.iter().map(|n| n.to_lowercase()).collect();

    for stem in all_stems {
        let entry = entries.get(stem).expect("stem in map");

        // Already-committed pair: just `.done`, image may or may not still exist.
        if let Some(done_path) = &entry.done {
            if entry.sidecar.is_some() {
                errors.push(PreflightError {
                    source: format!("{}.json", stem),
                    message: "both `.json` and `.json.done` present for the same stem".into(),
                });
                continue;
            }
            let info = read_done_info(done_path);
            completed.push(CompletedPair {
                stem: stem.clone(),
                done_path: done_path.display().to_string(),
                image_id: info.image_id,
                staged: info.staged,
                skipped: info.skipped,
            });
            continue;
        }

        let sidecar_path = match &entry.sidecar {
            Some(p) => p,
            None => {
                errors.push(PreflightError {
                    source: format!("{}.*", stem),
                    message: format!("no sidecar `{}.json` for image", stem),
                });
                continue;
            }
        };
        let image_path = match &entry.image {
            Some(p) => p,
            None => {
                errors.push(PreflightError {
                    source: format!("{}.json", stem),
                    message: format!("no image file paired with `{}.json`", stem),
                });
                continue;
            }
        };

        let raw = match std::fs::read_to_string(sidecar_path) {
            Ok(s) => s,
            Err(e) => {
                errors.push(PreflightError {
                    source: format!("{}.json", stem),
                    message: format!("could not read sidecar: {}", e),
                });
                continue;
            }
        };
        let sidecar = match parse_sidecar(&raw) {
            Ok(s) => s,
            Err(e) => {
                errors.push(PreflightError {
                    source: format!("{}.json", stem),
                    message: e,
                });
                continue;
            }
        };

        let image_filename = image_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_string();
        if sidecar.filename != image_filename {
            errors.push(PreflightError {
                source: format!("{}.json", stem),
                message: format!(
                    "`filename` is \"{}\" but paired image is `{}`",
                    sidecar.filename, image_filename
                ),
            });
            continue;
        }

        if let Some(name) = &sidecar.license_name {
            if !licenses_lower.contains(&name.to_lowercase()) {
                errors.push(PreflightError {
                    source: format!("{}.json", stem),
                    message: format!(
                        "license `{}` is not recognized by this server",
                        name
                    ),
                });
                continue;
            }
        }

        pending.push(PreflightPair {
            stem: stem.clone(),
            sidecar_path: sidecar_path.display().to_string(),
            image_path: image_path.display().to_string(),
            sidecar,
        });
    }

    // Subject slugs are validated server-side at commit, not here: the public
    // subjects list only includes subjects with at least one public image, so a
    // valid subject whose first image is in this very import would be hidden
    // from it — pre-validating against that list would wrongly block the import.
    pending.sort_by(|a, b| a.stem.cmp(&b.stem));
    completed.sort_by(|a, b| a.stem.cmp(&b.stem));

    Ok(PreflightResult {
        folder: folder.display().to_string(),
        pending,
        completed,
        errors,
        license_names: {
            let mut v: Vec<String> = licenses.into_iter().collect();
            v.sort();
            v
        },
    })
}

fn is_six_digits(s: &str) -> bool {
    s.len() == 6 && s.chars().all(|c| c.is_ascii_digit())
}

/// What a `.json.done` file says about how its pair was imported.
#[derive(Debug, Default, PartialEq, Eq)]
struct DoneInfo {
    image_id: Option<i64>,
    staged: bool,
    skipped: bool,
}

/// A `.done` sidecar is the original sidecar with an extra `committed` block
/// (see [`DoneMarker`]). Read it back so the UI can show what was imported.
fn read_done_info(path: &Path) -> DoneInfo {
    let committed = std::fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .and_then(|v| v.get("committed").cloned());
    let Some(c) = committed else {
        return DoneInfo::default();
    };
    DoneInfo {
        image_id: c.get("image_id").and_then(Value::as_i64),
        staged: c.get("staged").and_then(Value::as_bool).unwrap_or(false),
        skipped: c.get("skipped").is_some(),
    }
}

// ---------------------------------------------------------------------------
// Batch state
// ---------------------------------------------------------------------------

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ImportStatus {
    Pending,
    /// Direct: the image exists. Staged: it's waiting for review.
    Committed,
    /// Staged: a reviewer discarded this image before, so it wasn't uploaded.
    Skipped,
    Failed,
}

fn is_false(b: &bool) -> bool {
    !*b
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ImportItem {
    pub stem: String,
    pub sidecar_path: String,
    pub image_path: String,
    pub status: ImportStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_id: Option<i64>,
    /// Staged: the upload slot that holds this image's place in the review
    /// queue. Kept across pauses and failures so the place isn't lost.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pre_image_uuid: Option<String>,
    /// Staged: the file is in its slot, but the metadata isn't committed.
    #[serde(default, skip_serializing_if = "is_false")]
    pub uploaded: bool,
}

pub const DEFAULT_CONCURRENCY: u32 = 4;
pub const MAX_CONCURRENCY: u32 = 8;

fn default_concurrency() -> u32 {
    DEFAULT_CONCURRENCY
}

fn clamp_concurrency(n: u32) -> u32 {
    n.clamp(1, MAX_CONCURRENCY)
}

#[derive(Serialize, Deserialize, Clone)]
pub struct ImportsState {
    /// Set when the batch stages images into this pre-collection for review.
    /// Absent for direct imports, including every batch saved by older
    /// versions of the app.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pre_collection_id: Option<u64>,
    /// How many files upload at once.
    #[serde(default = "default_concurrency")]
    pub concurrency: u32,
    #[serde(default)]
    pub items: Vec<ImportItem>,
    /// Things worth knowing that aren't failures, e.g. an image that lost
    /// its place in the review queue.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

impl Default for ImportsState {
    fn default() -> Self {
        ImportsState {
            pre_collection_id: None,
            concurrency: DEFAULT_CONCURRENCY,
            items: Vec::new(),
            warnings: Vec::new(),
        }
    }
}

#[derive(Serialize)]
pub struct ImportsStateResponse {
    items: Vec<ImportItem>,
    active: bool,
    paused: bool,
    folder: Option<String>,
    pre_collection_id: Option<u64>,
    concurrency: u32,
    warnings: Vec<String>,
}

pub struct ActiveImports {
    pub(crate) collection_id: u64,
    pub(crate) folder: PathBuf,
    pub(crate) paused: AtomicBool,
}

#[derive(Default)]
pub struct ImportsAppState {
    inner: Mutex<Option<Arc<ActiveImports>>>,
}

/// Resets `ImportsAppState.inner` to `None` whenever the pipeline task
/// returns — including on panic. Without it, a panic would leave the state
/// marked active forever.
struct ImportsDispatcherGuard {
    app: tauri::AppHandle,
}

impl Drop for ImportsDispatcherGuard {
    fn drop(&mut self) {
        if let Some(state) = self.app.try_state::<ImportsAppState>() {
            if let Ok(mut guard) = state.inner.lock() {
                *guard = None;
            }
        }
    }
}

const IMPORTS_FILE: &str = "imports.json";

fn imports_state_path(app: &tauri::AppHandle, collection_id: u64) -> Result<PathBuf, String> {
    Ok(collection_dir(app, collection_id)?.join(IMPORTS_FILE))
}

pub(crate) fn load_imports_state(path: &Path) -> ImportsState {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

/// The folder a saved batch came from: every item's sidecar sits in it. The
/// state file doesn't record the folder itself, so after an app restart this
/// is the only place to find it.
fn batch_folder(state: &ImportsState) -> Option<PathBuf> {
    state
        .items
        .first()
        .and_then(|i| Path::new(&i.sidecar_path).parent())
        .map(Path::to_path_buf)
}

pub(crate) fn save_imports_state(path: &Path, state: &ImportsState) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let tmp = path.with_extension("json.tmp");
    let data = serde_json::to_vec_pretty(state).map_err(|e| e.to_string())?;
    std::fs::write(&tmp, &data).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, path).map_err(|e| e.to_string())?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Done markers
// ---------------------------------------------------------------------------

/// How a pair left the folder's to-do list; recorded in its `.json.done`.
pub(crate) enum DoneMarker {
    /// Imported directly as this image.
    Imported { image_id: i64 },
    /// Committed to a pre-collection, where it waits for review.
    Staged {
        pre_collection_id: u64,
        pre_image_uuid: String,
    },
    /// Not uploaded: a reviewer discarded this image before.
    SkippedPreviouslyRejected,
}

impl DoneMarker {
    fn committed_block(&self) -> Value {
        let at = chrono_now_iso8601();
        match self {
            DoneMarker::Imported { image_id } => {
                serde_json::json!({ "image_id": image_id, "at": at })
            }
            DoneMarker::Staged {
                pre_collection_id,
                pre_image_uuid,
            } => serde_json::json!({
                "staged": true,
                "pre_collection_id": pre_collection_id,
                "pre_image_uuid": pre_image_uuid,
                "at": at,
            }),
            DoneMarker::SkippedPreviouslyRejected => {
                serde_json::json!({ "skipped": "previously_rejected", "at": at })
            }
        }
    }
}

/// Rename `NNNNNN.json` → `NNNNNN.json.done`, adding a `committed` block that
/// records what happened. Returns the path of the renamed file.
pub(crate) fn mark_sidecar_done(sidecar_path: &Path, marker: &DoneMarker) -> Result<PathBuf, String> {
    let raw = std::fs::read_to_string(sidecar_path)
        .map_err(|e| format!("read sidecar: {}", e))?;
    let mut v: Value = serde_json::from_str(&raw)
        .map_err(|e| format!("parse sidecar for done-marking: {}", e))?;
    if let Some(map) = v.as_object_mut() {
        map.insert("committed".into(), marker.committed_block());
    } else {
        return Err("sidecar root must be an object".into());
    }
    let pretty = serde_json::to_vec_pretty(&v).map_err(|e| e.to_string())?;

    let done_path = {
        let mut p = sidecar_path.as_os_str().to_owned();
        p.push(".done");
        PathBuf::from(p)
    };
    let tmp = {
        let mut p = sidecar_path.as_os_str().to_owned();
        p.push(".done.tmp");
        PathBuf::from(p)
    };
    std::fs::write(&tmp, &pretty).map_err(|e| format!("write done sidecar: {}", e))?;
    std::fs::rename(&tmp, &done_path)
        .map_err(|e| format!("install done sidecar: {}", e))?;
    // The original `.json` becomes a stale duplicate; remove it.
    std::fs::remove_file(sidecar_path)
        .map_err(|e| format!("remove original sidecar: {}", e))?;
    Ok(done_path)
}

/// Avoid pulling in the chrono crate; emit RFC 3339 UTC manually.
fn chrono_now_iso8601() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let secs = dur.as_secs();
    let micros = dur.subsec_micros();
    let (sec, min_total, hour_total, mut days) = {
        let s = (secs % 60) as u32;
        let m_total = secs / 60;
        let m = (m_total % 60) as u32;
        let h_total = m_total / 60;
        let h = (h_total % 24) as u32;
        let d = h_total / 24;
        (s, m, h, d)
    };
    // Days since 1970-01-01.
    let mut year = 1970i32;
    loop {
        let leap = is_leap_year(year);
        let days_in_year = if leap { 366 } else { 365 };
        if days < days_in_year {
            break;
        }
        days -= days_in_year;
        year += 1;
    }
    let months_normal = [31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
    let mut month = 1u32;
    let leap = is_leap_year(year);
    for (i, &d_in_m) in months_normal.iter().enumerate() {
        let d_in_m = if i == 1 && leap { 29 } else { d_in_m };
        if (days as u32) < d_in_m {
            month = (i as u32) + 1;
            break;
        }
        days -= d_in_m as u64;
    }
    let day = (days as u32) + 1;
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:06}Z",
        year, month, day, hour_total, min_total, sec, micros
    )
}

fn is_leap_year(y: i32) -> bool {
    (y % 4 == 0 && y % 100 != 0) || y % 400 == 0
}

// ---------------------------------------------------------------------------
// Tauri commands
// ---------------------------------------------------------------------------

#[tauri::command]
pub async fn preflight_imports(
    folder: String,
    instance_url: String,
    access_token: String,
) -> Result<PreflightResult, String> {
    let folder = PathBuf::from(folder);
    let instance_url = instance_url.trim_end_matches('/').to_string();
    preflight_folder(&folder, &instance_url, &access_token).await
}

#[derive(Deserialize)]
pub struct ImportInput {
    stem: String,
    sidecar_path: String,
    image_path: String,
}

fn ensure_idle(app_state: &ImportsAppState) -> Result<(), String> {
    let guard = app_state
        .inner
        .lock()
        .map_err(|e| format!("app state lock: {}", e))?;
    if guard.is_some() {
        return Err("An import batch is already in progress.".into());
    }
    Ok(())
}

/// Mark the batch active and run the pipeline in the background.
#[allow(clippy::too_many_arguments)]
fn spawn_pipeline(
    app: tauri::AppHandle,
    app_state: &ImportsAppState,
    collection_id: u64,
    folder: PathBuf,
    state_path: PathBuf,
    instance_url: String,
    access_token: String,
    refresh_token: String,
) -> Result<(), String> {
    let active = Arc::new(ActiveImports {
        collection_id,
        folder,
        paused: AtomicBool::new(false),
    });
    {
        let mut guard = app_state
            .inner
            .lock()
            .map_err(|e| format!("app state lock: {}", e))?;
        *guard = Some(active.clone());
    }
    let tokens = Arc::new(Mutex::new(TokenState {
        access_token,
        refresh_token,
    }));
    let instance_url = instance_url.trim_end_matches('/').to_string();
    tauri::async_runtime::spawn(async move {
        let _guard = ImportsDispatcherGuard { app: app.clone() };
        import_pipeline::run(app, state_path, active, instance_url, tokens, collection_id)
            .await;
    });
    Ok(())
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn start_imports(
    app: tauri::AppHandle,
    app_state: tauri::State<'_, ImportsAppState>,
    collection_id: u64,
    folder: String,
    instance_url: String,
    access_token: String,
    refresh_token: String,
    items: Vec<ImportInput>,
    pre_collection_id: Option<u64>,
    concurrency: Option<u32>,
) -> Result<(), String> {
    ensure_idle(&app_state)?;

    let state_path = imports_state_path(&app, collection_id)?;
    let mut items: Vec<ImportItem> = items
        .into_iter()
        .map(|i| ImportItem {
            stem: i.stem,
            sidecar_path: i.sidecar_path,
            image_path: i.image_path,
            status: ImportStatus::Pending,
            error: None,
            image_id: None,
            pre_image_uuid: None,
            uploaded: false,
        })
        .collect();
    // Folder order is import order.
    items.sort_by(|a, b| a.stem.cmp(&b.stem));
    let state = ImportsState {
        pre_collection_id,
        concurrency: clamp_concurrency(concurrency.unwrap_or(DEFAULT_CONCURRENCY)),
        items,
        warnings: Vec::new(),
    };
    save_imports_state(&state_path, &state)?;

    spawn_pipeline(
        app,
        &app_state,
        collection_id,
        PathBuf::from(folder),
        state_path,
        instance_url,
        access_token,
        refresh_token,
    )
}

#[tauri::command]
pub async fn pause_imports(
    app_state: tauri::State<'_, ImportsAppState>,
) -> Result<(), String> {
    let guard = app_state
        .inner
        .lock()
        .map_err(|e| format!("app state lock: {}", e))?;
    if let Some(active) = guard.as_ref() {
        active.paused.store(true, Ordering::SeqCst);
    }
    Ok(())
}

#[tauri::command]
pub async fn resume_imports(
    app: tauri::AppHandle,
    app_state: tauri::State<'_, ImportsAppState>,
    collection_id: u64,
    instance_url: String,
    access_token: String,
    refresh_token: String,
    concurrency: Option<u32>,
) -> Result<(), String> {
    ensure_idle(&app_state)?;

    let state_path = imports_state_path(&app, collection_id)?;
    if !state_path.exists() {
        return Err("No import batch to resume.".into());
    }

    // Failed items get another chance; pending items run for the first time.
    let mut state = load_imports_state(&state_path);
    let folder = batch_folder(&state).ok_or("The saved import batch is empty.")?;
    for item in state.items.iter_mut() {
        if item.status == ImportStatus::Failed {
            item.status = ImportStatus::Pending;
            item.error = None;
        }
    }
    if let Some(n) = concurrency {
        state.concurrency = clamp_concurrency(n);
    }
    save_imports_state(&state_path, &state)?;

    spawn_pipeline(
        app,
        &app_state,
        collection_id,
        folder,
        state_path,
        instance_url,
        access_token,
        refresh_token,
    )
}

#[tauri::command]
pub async fn get_imports_state(
    app: tauri::AppHandle,
    app_state: tauri::State<'_, ImportsAppState>,
    collection_id: u64,
) -> Result<ImportsStateResponse, String> {
    let state_path = imports_state_path(&app, collection_id)?;
    let state = load_imports_state(&state_path);
    let (active, paused, folder) = {
        let guard = app_state
            .inner
            .lock()
            .map_err(|e| format!("app state lock: {}", e))?;
        match guard.as_ref() {
            Some(a) if a.collection_id == collection_id => (
                true,
                a.paused.load(Ordering::Relaxed),
                Some(a.folder.display().to_string()),
            ),
            _ => (
                false,
                false,
                batch_folder(&state).map(|f| f.display().to_string()),
            ),
        }
    };
    Ok(ImportsStateResponse {
        items: state.items,
        active,
        paused,
        folder,
        pre_collection_id: state.pre_collection_id,
        concurrency: state.concurrency,
        warnings: state.warnings,
    })
}

/// Forget the saved batch. A staged batch first cancels the upload slots it
/// still holds, so they don't hold up the review queue until they expire;
/// `force` skips that when the server can't be reached.
#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn clear_imports(
    app: tauri::AppHandle,
    app_state: tauri::State<'_, ImportsAppState>,
    collection_id: u64,
    instance_url: String,
    access_token: String,
    refresh_token: String,
    force: Option<bool>,
) -> Result<(), String> {
    {
        let guard = app_state
            .inner
            .lock()
            .map_err(|e| format!("app state lock: {}", e))?;
        if let Some(active) = guard.as_ref() {
            if active.collection_id == collection_id {
                return Err("Pause the in-progress batch before clearing.".into());
            }
        }
    }
    let path = imports_state_path(&app, collection_id)?;
    let state = load_imports_state(&path);
    if let (Some(pc), false) = (state.pre_collection_id, force.unwrap_or(false)) {
        let open: Vec<String> = state
            .items
            .iter()
            .filter(|i| i.status != ImportStatus::Committed && i.status != ImportStatus::Skipped)
            .filter_map(|i| i.pre_image_uuid.clone())
            .collect();
        if !open.is_empty() {
            let tokens = Mutex::new(TokenState {
                access_token,
                refresh_token,
            });
            import_pipeline::cancel_staged_slots(
                &app,
                &reqwest::Client::new(),
                instance_url.trim_end_matches('/'),
                &tokens,
                pc,
                &open,
            )
            .await
            .map_err(|e| {
                format!(
                    "Couldn't cancel the {} upload slot(s) this batch still holds: {}",
                    open.len(),
                    e
                )
            })?;
        }
    }
    if path.exists() {
        std::fs::remove_file(&path).map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_saved_by_older_versions_loads_as_a_direct_batch() {
        let raw = r#"{"items": [{"stem": "000001", "sidecar_path": "/f/000001.json",
            "image_path": "/f/000001.jpg", "status": "committed", "image_id": 7}]}"#;
        let state: ImportsState = serde_json::from_str(raw).unwrap();
        assert_eq!(state.pre_collection_id, None);
        assert_eq!(state.concurrency, DEFAULT_CONCURRENCY);
        assert!(state.warnings.is_empty());
        let item = &state.items[0];
        assert_eq!(item.status, ImportStatus::Committed);
        assert_eq!(item.image_id, Some(7));
        assert_eq!(item.pre_image_uuid, None);
        assert!(!item.uploaded);
    }

    #[test]
    fn ds_store_is_ignored_but_other_dotfiles_are_not() {
        assert!(is_ignored_file_name(".DS_Store"));
        assert!(!is_ignored_file_name(".ds_store.jpg"));
        assert!(!is_ignored_file_name("._000001.jpg"));
        assert!(!is_ignored_file_name("000001.jpg"));
    }

    #[test]
    fn staged_item_round_trips() {
        let state = ImportsState {
            pre_collection_id: Some(3),
            concurrency: 6,
            items: vec![ImportItem {
                stem: "000002".into(),
                sidecar_path: "/f/000002.json".into(),
                image_path: "/f/000002.tif".into(),
                status: ImportStatus::Pending,
                error: None,
                image_id: None,
                pre_image_uuid: Some("abc".into()),
                uploaded: true,
            }],
            warnings: vec!["note".into()],
        };
        let back: ImportsState =
            serde_json::from_str(&serde_json::to_string(&state).unwrap()).unwrap();
        assert_eq!(back.pre_collection_id, Some(3));
        assert_eq!(back.concurrency, 6);
        assert_eq!(back.items[0].pre_image_uuid.as_deref(), Some("abc"));
        assert!(back.items[0].uploaded);
        assert_eq!(back.warnings, vec!["note".to_string()]);
    }

    #[test]
    fn concurrency_is_clamped() {
        assert_eq!(clamp_concurrency(0), 1);
        assert_eq!(clamp_concurrency(5), 5);
        assert_eq!(clamp_concurrency(99), MAX_CONCURRENCY);
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "yd-imports-test-{}-{}",
            name,
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_sidecar(dir: &Path) -> PathBuf {
        let path = dir.join("000001.json");
        std::fs::write(&path, r#"{"filename": "000001.jpg", "title": "T"}"#).unwrap();
        path
    }

    #[test]
    fn done_markers_record_how_the_pair_was_imported() {
        let dir = temp_dir("markers");
        let cases = [
            (
                DoneMarker::Imported { image_id: 42 },
                DoneInfo { image_id: Some(42), staged: false, skipped: false },
            ),
            (
                DoneMarker::Staged {
                    pre_collection_id: 3,
                    pre_image_uuid: "u-1".into(),
                },
                DoneInfo { image_id: None, staged: true, skipped: false },
            ),
            (
                DoneMarker::SkippedPreviouslyRejected,
                DoneInfo { image_id: None, staged: false, skipped: true },
            ),
        ];
        for (marker, expected) in cases {
            let sidecar = write_sidecar(&dir);
            let done = mark_sidecar_done(&sidecar, &marker).unwrap();
            assert!(!sidecar.exists());
            assert_eq!(read_done_info(&done), expected);
            let v: Value = serde_json::from_str(&std::fs::read_to_string(&done).unwrap()).unwrap();
            assert_eq!(v["title"], "T");
            assert!(v["committed"]["at"].is_string());
            std::fs::remove_file(done).unwrap();
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
