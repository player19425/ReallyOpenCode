//! Reference data: official Dubias downloads (zstd chunks from bundle.json), SHA-256 verification, and a
//! local cache. Adapted from lmfpd `data.rs` (MIT) for async reqwest.

use std::fs;
use std::io::Read;
use std::path::Path;
use std::time::{Duration, SystemTime};

use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::dubias::codec;
use crate::dubias::ranker::Ranker;
use crate::dubias::{Calibration, Error};

/// Official sources, tried in order (the website first, then the npm mirror).
pub const DEFAULT_DATA_URLS: &[&str] = &[
    "https://lm.ikale.io/data/",
    "https://cdn.jsdmirror.com/npm/lmfpd-data@latest/",
];
const DATA_SCHEMA: &str = "lmfpd-data-v1";
const DETECTOR_SCHEMA: &str = "shared-detector-v2";
const BANK: &str = "unified_bank.json";
const BUNDLE: &str = "bundle.json";
const DETECTOR: &str = "shared_detector.bin";
const BUNDLE_TIMEOUT: Duration = Duration::from_secs(15);
const PART_TIMEOUT: Duration = Duration::from_secs(120);

pub(crate) struct Model {
    pub id: String,
    pub display_name: String,
    pub family: String,
    pub family_name: String,
}

/// The decoded bank and detector, ready for scoring.
pub(crate) struct ReferenceData {
    pub built_at: String,
    pub models: Vec<Model>,
    pub base_sha256: String,
    pub ranker: Ranker,
    pub rerank: Option<Vec<Vec<u32>>>,
    pub transitions: bool,
    /// The calibration output and its temperature, present only when its binding matches this detector.
    pub calibration: Option<(Calibration, f64)>,
}

/// A loaded reference plus metadata shown by the UI/API.
#[derive(Clone)]
pub(crate) struct LoadedReference {
    pub data: std::sync::Arc<ReferenceData>,
    /// SHA-256 of the decompressed `shared_detector.bin`, checked against `bundle.json`.
    pub detector_sha256: String,
    pub built_at: String,
    pub source: String,
    pub models: Vec<ModelMeta>,
    pub detector_bytes: usize,
}

#[derive(Clone, Debug, serde::Serialize)]
pub(crate) struct ModelMeta {
    pub id: String,
    pub display_name: String,
    pub family: String,
    pub family_name: String,
    pub response_count: u64,
}

#[derive(Deserialize)]
struct Bank {
    #[serde(default)]
    built_at: Option<String>,
    #[serde(default)]
    models: Vec<BankModel>,
}

#[derive(Deserialize)]
struct BankModel {
    id: String,
    display_name: String,
    family: String,
    family_name: String,
    response_count: f64,
}

fn string<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key)?.as_str()
}

fn strings(value: Option<&Value>) -> Option<Vec<&str>> {
    value?.as_array()?.iter().map(Value::as_str).collect()
}

fn calibration(detector: &Value, model_ids: &[&str]) -> Option<(Calibration, f64)> {
    let head = detector.get("calibration")?;
    let binding = head.get("binding")?;
    let shortlist_tau = if detector["rerank_version"] == 2 {
        "transition_tau"
    } else {
        "rerank_tau"
    };
    let tau = head
        .get(if detector.get("rerank").is_some() {
            shortlist_tau
        } else {
            "tau"
        })?
        .as_f64()?;
    let valid = string(head, "schema") == Some("shared-confidence-v2")
        && string(head, "method") == Some("ranking-temperature")
        && tau.is_finite()
        && (0.001..=1000.0).contains(&tau)
        && string(binding, "base_sha256")
            .is_some_and(|s| Some(s) == string(detector, "base_sha256"))
        && string(binding, "reference_sha256")
            .is_some_and(|s| Some(s) == string(detector, "source_reference_sha256"))
        && strings(binding.get("model_ids")).is_some_and(|ids| ids == model_ids);
    valid.then(|| {
        let output = Calibration {
            method: "ranking-temperature".into(),
            run: string(head, "calibration_run").unwrap_or_default().into(),
            tau,
            sha256: string(detector, "calibration_sha256").map(Into::into),
        };
        (output, tau)
    })
}

/// Decodes and cross-checks the bank and the detector. `bundle.json` repeats the bank's `built_at` and
/// model list, so it can stand in for `unified_bank.json` (the SDK does the same).
fn decode_data(
    bank: &[u8],
    detector: &[u8],
    bank_name: &str,
    detector_name: &str,
) -> Result<(ReferenceData, Vec<ModelMeta>), Error> {
    let bank: Bank =
        serde_json::from_slice(bank).map_err(|_| Error::new(format!("Cannot read {bank_name}.")))?;
    let cannot_read_detector = || Error::new(format!("Cannot read {detector_name}."));
    let decoded = codec::decode(detector).ok_or_else(cannot_read_detector)?;
    let header = &decoded.header;
    let model_ids = strings(header.get("model_ids")).unwrap_or_default();
    let response_counts = header
        .get("response_counts")
        .and_then(|v| decoded.vec(v))
        .unwrap_or_default();
    let matches = string(header, "schema") == Some(DETECTOR_SCHEMA)
        && bank.built_at.is_some()
        && bank.built_at.as_deref() == string(header, "bank_built_at")
        && bank.models.len() == model_ids.len()
        && response_counts.len() == model_ids.len()
        && bank
            .models
            .iter()
            .zip(&model_ids)
            .zip(&response_counts)
            .all(|((model, id), count)| model.id == *id && model.response_count == *count);
    if !matches {
        return Err(Error::new("The reference bank does not match its detector."));
    }
    let ranker = decoded
        .ranker(model_ids.len())
        .ok_or_else(cannot_read_detector)?;
    let calibration = calibration(header, &model_ids);
    let rerank = if let Some(value) = header.get("rerank") {
        let rows = value
            .as_array()
            .filter(|v| v.len() == model_ids.len())
            .ok_or_else(cannot_read_detector)?;
        let mut groups = Vec::with_capacity(rows.len());
        for row in rows {
            let numbers = decoded.vec(row).ok_or_else(cannot_read_detector)?;
            groups.push(numbers.into_iter().map(|x| x as u32).collect());
        }
        Some(groups)
    } else {
        None
    };
    let meta = bank
        .models
        .iter()
        .map(|m| ModelMeta {
            id: m.id.clone(),
            display_name: m.display_name.clone(),
            family: m.family.clone(),
            family_name: m.family_name.clone(),
            response_count: m.response_count as u64,
        })
        .collect();
    let data = ReferenceData {
        built_at: bank.built_at.unwrap_or_default(),
        base_sha256: string(header, "base_sha256")
            .ok_or_else(cannot_read_detector)?
            .into(),
        models: bank
            .models
            .into_iter()
            .map(|m| Model {
                id: m.id,
                display_name: m.display_name,
                family: m.family,
                family_name: m.family_name,
            })
            .collect(),
        ranker,
        rerank,
        transitions: header["rerank_version"] == 2,
        calibration,
    };
    Ok((data, meta))
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn verify_detector(bundle: &Value, detector: &[u8]) -> Result<String, String> {
    let expected = bundle
        .pointer("/files/shared_detector.bin/sha256")
        .and_then(Value::as_str)
        .ok_or_else(|| "bundle.json has no shared_detector.bin sha256".to_string())?;
    let actual = sha256_hex(detector);
    if actual != expected {
        return Err(format!(
            "shared_detector.bin checksum mismatch: expected {expected}, got {actual}"
        ));
    }
    Ok(actual)
}

/// Reads a local data directory holding `unified_bank.json` (or `bundle.json`) and `shared_detector.bin`.
pub(crate) fn load_dir(dir: &Path) -> Result<LoadedReference, Error> {
    let read = |name: &str| {
        fs::read(dir.join(name)).map_err(|_| Error::new(format!("Cannot read {}/{name}.", dir.display())))
    };
    let detector = read(DETECTOR)?;
    let bank_path = if dir.join(BANK).exists() {
        dir.join(BANK)
    } else {
        dir.join(BUNDLE)
    };
    let bank = fs::read(&bank_path)
        .map_err(|_| Error::new(format!("Cannot read {}.", bank_path.display())))?;
    let detector_sha256 = sha256_hex(&detector);
    let (data, models) = decode_data(
        &bank,
        &detector,
        &bank_path.display().to_string(),
        &format!("{}/{DETECTOR}", dir.display()),
    )?;
    Ok(LoadedReference {
        built_at: data.built_at.clone(),
        detector_sha256,
        source: format!("dir:{}", dir.display()),
        models,
        detector_bytes: detector.len(),
        data: std::sync::Arc::new(data),
    })
}

struct Cached {
    loaded: LoadedReference,
    /// The detector's SHA-256 from the cached `bundle.json`.
    version: String,
    checked_at: SystemTime,
}

/// Cache file: u32 LE `bundle.json` length, `bundle.json`, then the decompressed `shared_detector.bin`.
fn read_cache(path: &Path) -> Option<Cached> {
    let bytes = fs::read(path).ok()?;
    let checked_at = fs::metadata(path).and_then(|info| info.modified()).ok()?;
    let length = u32::from_le_bytes(bytes.get(..4)?.try_into().ok()?) as usize;
    let bundle_bytes = bytes.get(4..4usize.checked_add(length)?)?;
    let bundle: Value = serde_json::from_slice(bundle_bytes).ok()?;
    let version = bundle
        .pointer("/files/shared_detector.bin/sha256")?
        .as_str()?
        .to_string();
    let detector = &bytes[4 + length..];
    if verify_detector(&bundle, detector).ok()? != version {
        return None;
    }
    let (data, models) = decode_data(bundle_bytes, detector, BUNDLE, DETECTOR).ok()?;
    let loaded = LoadedReference {
        built_at: data.built_at.clone(),
        detector_sha256: version.clone(),
        source: format!("cache:{}", path.display()),
        models,
        detector_bytes: detector.len(),
        data: std::sync::Arc::new(data),
    };
    Some(Cached {
        loaded,
        version,
        checked_at,
    })
}

fn write_cache(path: &Path, bundle: &[u8], detector: &[u8]) -> Result<(), String> {
    let staging = path.with_extension(format!("tmp-{}", uuid::Uuid::new_v4().simple()));
    let mut packed = Vec::with_capacity(4 + bundle.len() + detector.len());
    packed.extend_from_slice(&(bundle.len() as u32).to_le_bytes());
    packed.extend_from_slice(bundle);
    packed.extend_from_slice(detector);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    fs::write(&staging, &packed).map_err(|e| e.to_string())?;
    fs::rename(&staging, path).map_err(|e| {
        let _ = fs::remove_file(&staging);
        e.to_string()
    })
}

fn decompress(compressed: &[u8]) -> Result<Vec<u8>, String> {
    let mut decoder =
        ruzstd::decoding::StreamingDecoder::new(compressed).map_err(|e| e.to_string())?;
    let mut content = Vec::new();
    decoder
        .read_to_end(&mut content)
        .map_err(|e| e.to_string())?;
    Ok(content)
}

async fn download(
    client: &reqwest::Client,
    url: &str,
    timeout: Duration,
) -> Result<Vec<u8>, String> {
    let response = client
        .get(url)
        .timeout(timeout)
        .send()
        .await
        .map_err(|e| e.to_string())?;
    if !response.status().is_success() {
        return Err(format!("HTTP {}", response.status().as_u16()));
    }
    response
        .bytes()
        .await
        .map(|bytes| bytes.to_vec())
        .map_err(|e| e.to_string())
}

fn schema_text(value: &Value) -> String {
    match value {
        Value::Null => "undefined".into(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

async fn refresh_from(
    client: &reqwest::Client,
    source: &str,
    cache: &Path,
    cached_version: Option<&str>,
) -> Result<Option<LoadedReference>, String> {
    let bundle_bytes = download(client, &format!("{source}{BUNDLE}"), BUNDLE_TIMEOUT).await?;
    let bundle: Value = serde_json::from_slice(&bundle_bytes).map_err(|e| e.to_string())?;
    let (schema, detector_schema) = (&bundle["schema"], &bundle["detector_schema"]);
    if schema != DATA_SCHEMA || detector_schema != DETECTOR_SCHEMA {
        return Err(format!(
            "data schema {}/{} is not supported (expected {DATA_SCHEMA}/{DETECTOR_SCHEMA})",
            schema_text(schema),
            schema_text(detector_schema),
        ));
    }
    let file = &bundle["files"][DETECTOR];
    let expected = file["sha256"]
        .as_str()
        .ok_or_else(|| "bundle.json has no detector sha256".to_string())?;
    if cached_version.is_some() && Some(expected) == cached_version {
        let _ = touch(cache);
        return Ok(None);
    }
    let parts = file["parts"]
        .as_array()
        .ok_or_else(|| "bundle.json has no detector parts".to_string())?;
    let mut compressed = Vec::new();
    for part in parts {
        let part = part
            .as_str()
            .ok_or_else(|| "bundle.json has an invalid detector part".to_string())?;
        compressed.extend(download(client, &format!("{source}chunks/{part}"), PART_TIMEOUT).await?);
    }
    let detector = decompress(&compressed)?;
    let sha = verify_detector(&bundle, &detector)?;
    let (data, models) = decode_data(&bundle_bytes, &detector, BUNDLE, DETECTOR)
        .map_err(|e| e.to_string())?;
    write_cache(cache, &bundle_bytes, &detector)?;
    Ok(Some(LoadedReference {
        built_at: data.built_at.clone(),
        detector_sha256: sha,
        source: source.to_string(),
        models,
        detector_bytes: detector.len(),
        data: std::sync::Arc::new(data),
    }))
}

fn touch(path: &Path) -> std::io::Result<()> {
    fs::File::options()
        .write(true)
        .open(path)?
        .set_modified(SystemTime::now())
}

fn is_url(source: &str) -> bool {
    let lower = source.get(..8).unwrap_or(source).to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://")
}

/// Loads the reference data. A single local directory is read as is. For URLs, returns a fresh cache
/// immediately (refreshing in the background only when `ttl` elapsed); without a usable cache it
/// downloads from the first working source and verifies the detector's SHA-256.
pub(crate) async fn load(
    client: &reqwest::Client,
    sources: &[String],
    cache: &Path,
    ttl: f64,
) -> Result<LoadedReference, Error> {
    if let [source] = sources
        && !is_url(source)
    {
        return load_dir(Path::new(source));
    }
    if let Some(cached) = read_cache(cache) {
        if SystemTime::now()
            .duration_since(cached.checked_at)
            .is_ok_and(|age| age.as_secs_f64() >= ttl)
        {
            let (client, sources, cache) = (client.clone(), sources.to_vec(), cache.to_path_buf());
            let version = cached.version.clone();
            tokio::spawn(async move {
                let _ = refresh_from(&client, &sources[0], &cache, Some(&version)).await;
            });
        }
        return Ok(cached.loaded);
    }
    let mut failures = Vec::new();
    for source in sources {
        match refresh_from(client, source, cache, None).await {
            Ok(Some(loaded)) => return Ok(loaded),
            Ok(None) => {}
            Err(cause) => failures.push(format!("{source} ({cause})")),
        }
    }
    Err(Error::new(format!(
        "cannot download Dubias reference data from {}. Check the network or set a local data directory with unified_bank.json and shared_detector.bin.",
        failures.join(", ")
    )))
}
