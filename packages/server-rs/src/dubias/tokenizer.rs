//! Tokenizer probe model: open-set Bayesian identification over tokenizer classes, ported from
//! `shared/tokenizer-bank.ts`, `shared/tokenizer-posterior.ts` and `shared/tokenizer-probe.ts`
//! (MIT, Ikaleio/dubias). The bank is embedded (`tokenizer_bank.json`).

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use regex::RegexBuilder;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Model parameters, same constants as the reference (`TOKENIZER_MODEL`).
const PRIOR_KNOWN: f64 = 0.8;
const PRIOR_RELATIVE: f64 = 0.1;
const PRIOR_ALIEN: f64 = 0.1;
const KNOWN_RATES: [(f64, f64); 3] = [(0.02, 0.4), (0.06, 0.4), (0.15, 0.2)];
const RELATIVE_RATES: [(f64, f64); 3] = [(0.2, 0.3), (0.4, 0.4), (0.7, 0.3)];
const NARROW: f64 = 0.02;
const WIDE: f64 = 0.85;
const FLOOR: f64 = 1e-6;
const OFFSET_WINDOW: i64 = 3;
const ALIEN_SPREAD: f64 = 0.15;
const MINIMUM_PROBES: usize = 4;
pub const MAXIMUM_PROBES: usize = 20;
const STOP_AT: f64 = 0.99;
const MINIMUM_GAIN: f64 = 1e-4;
const PLANNED: usize = 24;
const BASELINE_RATE: f64 = KNOWN_RATES[0].0;
const PLAN_KNOWN_RATE: f64 = 0.06;
const PLAN_RELATIVE_RATE: f64 = 0.4;
const PLAN_WINDOW: f64 = 24.0;

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct TokenizerProbe {
    pub id: String,
    pub category: Option<String>,
    pub text: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct TokenizerClass {
    pub id: String,
    pub lab: String,
    pub lab_name: String,
    #[serde(default)]
    pub series: String,
    #[serde(default)]
    pub series_zh: String,
    #[serde(default)]
    pub members: Vec<String>,
    pub aliases: Vec<String>,
    pub counts: Vec<i64>,
    #[serde(default)]
    pub alternatives: Option<HashMap<String, Vec<i64>>>,
    #[serde(default)]
    pub note: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct TokenizerApiModel {
    pub pattern: String,
    pub vendor: String,
    pub class: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct TokenizerWrapper {
    pub prefix: String,
    pub suffix: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct TokenizerBank {
    pub schema: String,
    pub generated_at: String,
    #[serde(default)]
    pub source: Value,
    pub wrapper: TokenizerWrapper,
    pub probes: Vec<TokenizerProbe>,
    pub classes: Vec<TokenizerClass>,
    pub api_models: Vec<TokenizerApiModel>,
}

static BANK: LazyLock<Result<TokenizerBank, String>> = LazyLock::new(|| {
    let bank: TokenizerBank = serde_json::from_str(include_str!("tokenizer_bank.json"))
        .map_err(|e| format!("tokenizer bank JSON is invalid: {e}"))?;
    validate(&bank)?;
    Ok(bank)
});

static PREPARED: LazyLock<Result<Prepared, String>> = LazyLock::new(|| {
    BANK.as_ref().map(|bank| Prepared::new(bank)).map_err(Clone::clone)
});

fn validate(bank: &TokenizerBank) -> Result<(), String> {
    if bank.schema != "tokenizer-bank-v1" {
        return Err("The tokenizer bank schema must be tokenizer-bank-v1.".into());
    }
    if bank.probes.is_empty() || bank.classes.len() < 2 {
        return Err(
            "The tokenizer bank needs a nonempty probes array and at least two classes.".into(),
        );
    }
    let mut ids = HashSet::new();
    for class in &bank.classes {
        if !ids.insert(class.id.as_str()) {
            return Err(format!(
                "Tokenizer class {} occurs more than one time in the bank.",
                class.id
            ));
        }
        if class.counts.len() != bank.probes.len() {
            return Err(format!(
                "Tokenizer class {} needs one integer count for each probe text.",
                class.id
            ));
        }
        for alias in &class.aliases {
            validate_pattern(alias)
                .map_err(|e| format!("Tokenizer alias `{alias}` is not a valid regex: {e}"))?;
        }
    }
    for model in &bank.api_models {
        if let Some(class) = &model.class
            && !ids.contains(class.as_str())
        {
            return Err(format!(
                "API model pattern {} points to class {class}, which is not in the tokenizer bank.",
                model.pattern
            ));
        }
        validate_pattern(&model.pattern)
            .map_err(|e| format!("Tokenizer pattern `{}` is not valid: {e}", model.pattern))?;
    }
    Ok(())
}

/// The bank uses JavaScript regular expressions; a few aliases use a trailing negative lookahead
/// such as `^deepseek-r1(?!-distill)`. Rust's `regex` has no lookaround, so those patterns are
/// split into an anchored base and an anchored forbidden follow-up.
fn split_lookahead(pattern: &str) -> Option<(&str, &str)> {
    let start = pattern.find("(?!")?;
    let rest = &pattern[start + 3..];
    let end = rest.find(')')?;
    let tail = &rest[end + 1..];
    // Only a trailing lookahead is needed by the embedded bank; treat any other unsupported
    // lookaround construct as a validation error.
    if !tail.is_empty() {
        return None;
    }
    Some((&pattern[..start], &rest[..end]))
}

fn validate_pattern(pattern: &str) -> Result<(), String> {
    if let Some((base, neg)) = split_lookahead(pattern) {
        RegexBuilder::new(base)
            .case_insensitive(true)
            .build()
            .map_err(|e| e.to_string())?;
        RegexBuilder::new(&format!("^(?:{neg})"))
            .case_insensitive(true)
            .build()
            .map_err(|e| e.to_string())?;
        return Ok(());
    }
    if pattern.contains("(?") {
        return Err("unsupported lookaround".into());
    }
    RegexBuilder::new(pattern)
        .case_insensitive(true)
        .build()
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// The embedded tokenizer bank, or a clear error if it failed validation.
pub fn bank() -> Result<&'static TokenizerBank, String> {
    BANK.as_ref().map_err(Clone::clone)
}

pub fn wrap_probe(bank: &TokenizerBank, text: &str) -> String {
    format!("{}{}{}", bank.wrapper.prefix, text, bank.wrapper.suffix)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenizerObservation {
    /// `None` is the baseline, which sends only the wrapper.
    pub probe: Option<String>,
    pub tokens: u64,
    #[serde(rename = "responseModel", skip_serializing_if = "Option::is_none")]
    pub response_model: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClassScore {
    pub id: String,
    pub exact: f64,
    pub related: f64,
    pub matched: usize,
    pub compared: usize,
    pub overhead: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LabScore {
    pub lab: String,
    pub lab_name: String,
    pub total: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TokenizerPosterior {
    pub classes: Vec<ClassScore>,
    pub labs: Vec<LabScore>,
    pub unknown: f64,
    pub alien: f64,
    pub answered: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClaimCheck {
    pub expected: Vec<String>,
    pub vendor: String,
    #[serde(rename = "firstParty")]
    pub first_party: bool,
    pub probability: f64,
    pub status: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TokenizerVerdict {
    pub kind: String,
    pub top: ClassScore,
    pub confidence: f64,
    pub claim: Option<ClaimCheck>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProbeStep {
    pub probe: Option<String>,
    pub state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tokens: Option<u64>,
    #[serde(rename = "responseModel", skip_serializing_if = "Option::is_none")]
    pub response_model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(rename = "errorCode", skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    #[serde(rename = "httpStatus", skip_serializing_if = "Option::is_none")]
    pub http_status: Option<u16>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TokenizerRun {
    pub steps: Vec<ProbeStep>,
    pub observations: Vec<TokenizerObservation>,
    pub posterior: Option<TokenizerPosterior>,
    pub verdict: Option<TokenizerVerdict>,
    #[serde(rename = "baselineDrift")]
    pub baseline_drift: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub http_status: Option<u16>,
    pub cancelled: bool,
}

impl TokenizerRun {
    /// The report shape saved with a detection (`fpd-tokenizer-v1`).
    pub fn report(&self, bank: &TokenizerBank, model: &str) -> Value {
        let mut value = json!({
            "schema": "fpd-tokenizer-v1",
            "created_at": crate::util::now_ms(),
            "model": (!model.is_empty()).then_some(model),
            "bank": {
                "generated_at": bank.generated_at,
                "classes": bank.classes.len(),
                "probes": bank.probes.len(),
                "archive_manifest_sha256": bank.source.get("archive_manifest_sha256"),
            },
            "cancelled": self.cancelled,
            "baseline_drift": self.baseline_drift,
            "steps": self.steps,
            "observations": self.observations,
            "verdict": self.verdict,
            "unknown": self.posterior.as_ref().map(|p| p.unknown),
            "labs": self.posterior.as_ref().map(|p| p.labs.iter().take(5).collect::<Vec<_>>()),
            "classes": self.posterior.as_ref().map(|p| p.classes.iter().take(10).collect::<Vec<_>>()),
        });
        if let Some(error) = &self.error {
            value["error"] = json!({
                "code": self.error_code.clone().unwrap_or_else(|| "network".into()),
                "message": error,
                "http_status": self.http_status,
            });
        }
        value
    }
}

struct Prepared {
    index: HashMap<String, usize>,
    values: Vec<Vec<Vec<f64>>>,
    alien_scale: Vec<f64>,
}

impl Prepared {
    fn new(bank: &TokenizerBank) -> Self {
        let index = bank
            .probes
            .iter()
            .enumerate()
            .map(|(j, probe)| (probe.id.clone(), j))
            .collect();
        let values: Vec<Vec<Vec<f64>>> = bank
            .classes
            .iter()
            .map(|class| {
                (0..bank.probes.len())
                    .map(|j| {
                        class
                            .alternatives
                            .as_ref()
                            .and_then(|alt| alt.get(&j.to_string()))
                            .map(|values| values.iter().map(|&v| v as f64).collect())
                            .unwrap_or_else(|| vec![class.counts[j] as f64])
                    })
                    .collect()
            })
            .collect();
        let alien_scale = (0..bank.probes.len())
            .map(|j| {
                let mut sorted: Vec<i64> = bank.classes.iter().map(|c| c.counts[j]).collect();
                sorted.sort_unstable();
                let median = sorted[sorted.len() / 2] as f64;
                let scale = (0.15f64).max((ALIEN_SPREAD * median).max(1.5));
                (-1.0 / scale).exp()
            })
            .collect();
        Self {
            index,
            values,
            alien_scale,
        }
    }

    fn allowed(&self, class: usize, j: i64) -> &[f64] {
        if j == -1 {
            &[0.0]
        } else {
            &self.values[class][j as usize]
        }
    }
}

struct Datum {
    j: i64,
    tokens: f64,
}

fn log_sum_exp(values: &[f64]) -> f64 {
    let top = values.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    if top == f64::NEG_INFINITY {
        return top;
    }
    top + values.iter().map(|v| (v - top).exp()).sum::<f64>().ln()
}

fn log_geometric(distance: f64, p: f64) -> f64 {
    ((1.0 - p) / (1.0 + p)).ln() + distance.abs() * p.ln()
}

fn log_residual(distance: f64, rate: f64) -> f64 {
    log_sum_exp(&[
        (1.0 - rate).ln() + log_geometric(distance, NARROW),
        rate.ln() + log_geometric(distance, WIDE),
        FLOOR.ln(),
    ])
}

fn nearest(delta: f64, allowed: &[f64]) -> f64 {
    let mut best = f64::INFINITY;
    let mut diff = f64::INFINITY;
    for &value in allowed {
        let candidate = (delta - value).abs();
        if candidate < best {
            best = candidate;
            diff = delta - value;
        }
    }
    diff
}

fn data(prepared: &Prepared, observations: &[TokenizerObservation]) -> Result<Vec<Datum>, String> {
    observations
        .iter()
        .map(|observation| match &observation.probe {
            None => Ok(Datum {
                j: -1,
                tokens: observation.tokens as f64,
            }),
            Some(id) => {
                let j = *prepared
                    .index
                    .get(id)
                    .ok_or_else(|| format!("Probe text {id} is not in the tokenizer bank."))?;
                Ok(Datum {
                    j: j as i64,
                    tokens: observation.tokens as f64,
                })
            }
        })
        .collect()
}

fn offsets(baseline: f64) -> Vec<f64> {
    (-OFFSET_WINDOW..=OFFSET_WINDOW)
        .map(|i| baseline + i as f64)
        .collect()
}

fn class_evidence(
    prepared: &Prepared,
    rows: &[Datum],
    class: usize,
    grid: &[(f64, f64)],
    baseline: f64,
) -> (f64, f64) {
    let mut terms = Vec::new();
    let mut best_log = f64::NEG_INFINITY;
    let mut best_offset = baseline;
    let prior = -((2 * OFFSET_WINDOW + 1) as f64).ln();
    for offset in offsets(baseline) {
        let residuals: Vec<f64> = rows
            .iter()
            .map(|row| nearest(row.tokens - offset, prepared.allowed(class, row.j)))
            .collect();
        for &(rate, weight) in grid {
            let log: f64 = residuals
                .iter()
                .zip(rows)
                .map(|(value, row)| {
                    log_residual(*value, if row.j == -1 { BASELINE_RATE } else { rate })
                })
                .sum();
            terms.push(prior + weight.ln() + log);
            if log > best_log {
                best_log = log;
                best_offset = offset;
            }
        }
    }
    (log_sum_exp(&terms), best_offset)
}

fn alien_evidence(prepared: &Prepared, rows: &[Datum], size: usize, baseline: f64) -> f64 {
    let prior = -((2 * OFFSET_WINDOW + 1) as f64).ln();
    let terms: Vec<f64> = offsets(baseline)
        .iter()
        .map(|&offset| {
            let log: f64 = rows
                .iter()
                .map(|row| {
                    if row.j == -1 {
                        return log_residual(row.tokens - offset, BASELINE_RATE);
                    }
                    let j = row.j as usize;
                    let density: f64 = (0..size)
                        .map(|c| {
                            log_geometric(
                                nearest(row.tokens - offset, &prepared.values[c][j]),
                                prepared.alien_scale[j],
                            )
                            .exp()
                        })
                        .sum::<f64>()
                        / size as f64;
                    (density + FLOOR).ln()
                })
                .sum();
            prior + log
        })
        .collect();
    log_sum_exp(&terms)
}

/// Posterior over tokenizer classes/hypotheses. Returns `None` until the first baseline is answered.
pub fn tokenizer_posterior(
    observations: &[TokenizerObservation],
) -> Result<Option<TokenizerPosterior>, String> {
    let prepared = PREPARED.as_ref().map_err(Clone::clone)?;
    let bank = bank()?;
    let rows = data(prepared, observations)?;
    let Some(first) = rows.iter().find(|row| row.j == -1) else {
        return Ok(None);
    };
    let size = bank.classes.len();
    let known: Vec<(f64, f64)> = (0..size)
        .map(|c| class_evidence(prepared, &rows, c, &KNOWN_RATES, first.tokens))
        .collect();
    let relative: Vec<(f64, f64)> = (0..size)
        .map(|c| class_evidence(prepared, &rows, c, &RELATIVE_RATES, first.tokens))
        .collect();
    let logs_known: Vec<f64> = known
        .iter()
        .map(|(log, _)| (PRIOR_KNOWN / size as f64).ln() + log)
        .collect();
    let logs_relative: Vec<f64> = relative
        .iter()
        .map(|(log, _)| (PRIOR_RELATIVE / size as f64).ln() + log)
        .collect();
    let log_alien = PRIOR_ALIEN.ln() + alien_evidence(prepared, &rows, size, first.tokens);
    let mut all = logs_known.clone();
    all.extend_from_slice(&logs_relative);
    all.push(log_alien);
    let evidence = log_sum_exp(&all);
    let probes: Vec<&Datum> = rows.iter().filter(|row| row.j != -1).collect();
    let mut classes: Vec<ClassScore> = bank
        .classes
        .iter()
        .enumerate()
        .map(|(c, item)| ClassScore {
            id: item.id.clone(),
            exact: (logs_known[c] - evidence).exp(),
            related: (logs_relative[c] - evidence).exp(),
            matched: probes
                .iter()
                .filter(|row| {
                    nearest(row.tokens - known[c].1, &prepared.values[c][row.j as usize]) == 0.0
                })
                .count(),
            compared: probes.len(),
            overhead: known[c].1,
        })
        .collect();
    classes.sort_by(|a, b| {
        (b.exact + b.related)
            .total_cmp(&(a.exact + a.related))
            .then_with(|| a.id.cmp(&b.id))
    });
    let mut labs: Vec<LabScore> = Vec::new();
    for (c, item) in bank.classes.iter().enumerate() {
        let total = (logs_known[c] - evidence).exp() + (logs_relative[c] - evidence).exp();
        if let Some(lab) = labs.iter_mut().find(|lab| lab.lab == item.lab) {
            lab.total += total;
        } else {
            labs.push(LabScore {
                lab: item.lab.clone(),
                lab_name: item.lab_name.clone(),
                total,
            });
        }
    }
    labs.sort_by(|a, b| b.total.total_cmp(&a.total));
    let alien = (log_alien - evidence).exp();
    let unknown = alien + classes.iter().map(|score| score.related).sum::<f64>();
    Ok(Some(TokenizerPosterior {
        classes,
        labs,
        unknown,
        alien,
        answered: probes.len(),
    }))
}

/// Stops once one class or the unknown hypothesis is settled, or when the probe budget runs out.
pub fn probing_done(posterior: &TokenizerPosterior, maximum: usize) -> bool {
    if posterior.answered >= maximum {
        return true;
    }
    if posterior.answered < MINIMUM_PROBES {
        return false;
    }
    let top = &posterior.classes[0];
    top.exact.max(posterior.unknown) >= STOP_AT
}

fn density_of(distance: f64, rate: f64) -> f64 {
    log_residual(distance, rate).exp()
}

/// Plans the next batch with the pairwise Bhattacharyya surrogate (greedy submodular batch).
pub fn next_probes(
    posterior: Option<&TokenizerPosterior>,
    asked: &HashSet<String>,
    count: usize,
) -> Result<Vec<String>, String> {
    let prepared = PREPARED.as_ref().map_err(Clone::clone)?;
    let bank = bank()?;
    #[derive(Clone)]
    struct Atom {
        group: String,
        weight: f64,
        kind: u8, // 0 known, 1 relative, 2 alien
        c: usize,
    }
    let position: HashMap<&str, usize> = bank
        .classes
        .iter()
        .enumerate()
        .map(|(c, item)| (item.id.as_str(), c))
        .collect();
    let mut atoms: Vec<Atom> = Vec::new();
    match posterior {
        Some(posterior) => {
            for score in posterior.classes.iter().take(PLANNED) {
                let Some(&c) = position.get(score.id.as_str()) else {
                    continue;
                };
                atoms.push(Atom {
                    group: score.id.clone(),
                    weight: score.exact,
                    kind: 0,
                    c,
                });
                if score.related > 0.0 {
                    atoms.push(Atom {
                        group: "unknown".into(),
                        weight: score.related,
                        kind: 1,
                        c,
                    });
                }
            }
            if posterior.alien > 0.0 {
                atoms.push(Atom {
                    group: "unknown".into(),
                    weight: posterior.alien,
                    kind: 2,
                    c: 0,
                });
            }
        }
        None => {
            for (c, item) in bank.classes.iter().enumerate() {
                atoms.push(Atom {
                    group: item.id.clone(),
                    weight: 1.0,
                    kind: 0,
                    c,
                });
            }
        }
    }
    let total: f64 = atoms.iter().map(|a| a.weight).sum::<f64>();
    let total = if total == 0.0 { 1.0 } else { total };
    let mut pairs: Vec<(usize, usize, f64)> = Vec::new();
    for a in 0..atoms.len() {
        for b in a + 1..atoms.len() {
            if atoms[a].group != atoms[b].group {
                pairs.push((
                    a,
                    b,
                    (atoms[a].weight * atoms[b].weight).sqrt() / total,
                ));
            }
        }
    }
    let plan_tables: Vec<(f64, usize)> = (0..bank.probes.len())
        .map(|j| {
            let values: Vec<f64> = prepared.values.iter().map(|v| v[j][0]).collect();
            let low = values.iter().copied().fold(f64::INFINITY, f64::min) - PLAN_WINDOW;
            let high = values.iter().copied().fold(f64::NEG_INFINITY, f64::max) + PLAN_WINDOW;
            (low, (high - low + 1.0).max(1.0) as usize)
        })
        .collect();
    // roots[(j, atom)] -> normalized sqrt predictive distribution over the outcome window.
    let mut roots: HashMap<(usize, usize), Vec<f64>> = HashMap::new();
    for j in 0..bank.probes.len() {
        let (low, size) = plan_tables[j];
        for (a_index, atom) in atoms.iter().enumerate() {
            let raw: Vec<f64> = (0..size)
                .map(|i| {
                    let y = low + i as f64;
                    match atom.kind {
                        0 | 1 => {
                            let rate = if atom.kind == 0 {
                                PLAN_KNOWN_RATE
                            } else {
                                PLAN_RELATIVE_RATE
                            };
                            density_of(y - prepared.values[atom.c][j][0], rate)
                        }
                        _ => prepared
                            .values
                            .iter()
                            .map(|item| {
                                log_geometric(y - item[j][0], prepared.alien_scale[j]).exp()
                            })
                            .sum::<f64>(),
                    }
                })
                .collect();
            let norm: f64 = raw.iter().sum();
            let norm = if norm == 0.0 { 1.0 } else { norm };
            roots.insert((j, a_index), raw.into_iter().map(|v| (v / norm).sqrt()).collect());
        }
    }
    let dot = |a: &[f64], b: &[f64]| -> f64 { a.iter().zip(b).map(|(x, y)| x * y).sum() };
    let candidates: Vec<usize> = bank
        .probes
        .iter()
        .enumerate()
        .filter(|(_, probe)| !asked.contains(&probe.id))
        .map(|(j, _)| j)
        .collect();
    let mut coefficients: HashMap<usize, Vec<f64>> = HashMap::new();
    for &j in &candidates {
        let values = pairs
            .iter()
            .map(|&(a, b, _)| dot(&roots[&(j, a)], &roots[&(j, b)]))
            .collect();
        coefficients.insert(j, values);
    }
    let mut remaining = vec![1.0f64; pairs.len()];
    let mut chosen: Vec<usize> = Vec::new();
    while chosen.len() < count {
        let mut best: Option<(usize, f64)> = None;
        for &j in &candidates {
            if chosen.contains(&j) {
                continue;
            }
            let bc = &coefficients[&j];
            let gain: f64 = pairs
                .iter()
                .enumerate()
                .map(|(t, (_, _, weight))| weight * remaining[t] * (1.0 - bc[t]))
                .sum();
            if best.is_none_or(|(_, best_gain)| gain > best_gain) {
                best = Some((j, gain));
            }
        }
        let Some((j, gain)) = best else { break };
        if gain < MINIMUM_GAIN {
            break;
        }
        chosen.push(j);
        let bc = &coefficients[&j];
        for (t, value) in bc.iter().enumerate() {
            remaining[t] *= value;
        }
    }
    Ok(chosen
        .into_iter()
        .map(|j| bank.probes[j].id.clone())
        .collect())
}

fn normalize_model(model: &str) -> String {
    let lower = model.trim().to_lowercase();
    let without_prefix = lower.rsplit('/').next().unwrap_or(&lower);
    let without_tag = without_prefix.split(':').next().unwrap_or(without_prefix);
    without_tag.to_string()
}

fn matches(pattern: &str, text: &str) -> bool {
    if let Some((base, neg)) = split_lookahead(pattern) {
        let base = RegexBuilder::new(base).case_insensitive(true).build();
        let neg = RegexBuilder::new(&format!("^(?:{neg})"))
            .case_insensitive(true)
            .build();
        return match (base, neg) {
            (Ok(base), Ok(neg)) => base
                .find(text)
                .is_some_and(|found| !neg.is_match(&text[found.end()..])),
            _ => false,
        };
    }
    RegexBuilder::new(pattern)
        .case_insensitive(true)
        .build()
        .is_ok_and(|regex| regex.is_match(text))
}

/// Maps a model id to the tokenizer classes it is served with.
fn expected_classes(bank: &TokenizerBank, model: &str) -> Option<ClaimCheck> {
    let id = normalize_model(model);
    if id.is_empty() {
        return None;
    }
    if let Some(vendor) = bank
        .api_models
        .iter()
        .find(|entry| matches(&entry.pattern, &id))
    {
        return Some(ClaimCheck {
            expected: vendor.class.iter().cloned().collect(),
            vendor: vendor.vendor.clone(),
            first_party: true,
            probability: 0.0,
            status: "uncertain".into(),
        });
    }
    let classes: Vec<&TokenizerClass> = bank
        .classes
        .iter()
        .filter(|item| item.aliases.iter().any(|alias| matches(alias, &id)))
        .collect();
    if classes.is_empty() {
        return None;
    }
    Some(ClaimCheck {
        expected: classes.iter().map(|c| c.id.clone()).collect(),
        vendor: classes[0].lab_name.clone(),
        first_party: false,
        probability: 0.0,
        status: "uncertain".into(),
    })
}

pub fn tokenizer_verdict(posterior: &TokenizerPosterior, model: &str) -> Result<TokenizerVerdict, String> {
    let bank = bank()?;
    let by_exact = posterior
        .classes
        .iter()
        .reduce(|best, score| if score.exact > best.exact { score } else { best })
        .ok_or("no tokenizer classes")?;
    let by_related = posterior
        .classes
        .iter()
        .reduce(|best, score| {
            if score.related > best.related {
                score
            } else {
                best
            }
        })
        .ok_or("no tokenizer classes")?;
    let (kind, top, confidence) = if by_exact.exact >= posterior.unknown {
        ("exact", by_exact.clone(), by_exact.exact)
    } else if by_related.related >= posterior.alien {
        ("related", by_related.clone(), by_related.related)
    } else {
        ("unknown", posterior.classes[0].clone(), posterior.unknown)
    };
    let claim = if model.is_empty() {
        None
    } else {
        expected_classes(bank, model).map(|mut claim| {
            let probability = if !claim.expected.is_empty() {
                posterior
                    .classes
                    .iter()
                    .filter(|score| claim.expected.contains(&score.id))
                    .map(|score| score.exact + if claim.first_party { 0.0 } else { score.related })
                    .sum()
            } else {
                posterior.unknown
            };
            claim.probability = probability;
            claim.status = if probability >= 0.9 {
                "consistent".into()
            } else if probability <= 0.1 {
                "inconsistent".into()
            } else {
                "uncertain".into()
            };
            claim
        })
    };
    Ok(TokenizerVerdict {
        kind: kind.into(),
        top,
        confidence,
        claim,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_bank_validates() {
        let bank = bank().unwrap();
        assert_eq!(bank.schema, "tokenizer-bank-v1");
        assert!(bank.classes.len() >= 2);
        assert_eq!(bank.probes.len(), 72);
        assert!(bank.probes.iter().any(|p| p.id == "cjk-common"));
    }

    #[test]
    fn posterior_identifies_exact_class_from_simulated_counts() {
        let bank = bank().unwrap();
        let class = &bank.classes[0];
        let mut observations = vec![TokenizerObservation {
            probe: None,
            tokens: 10,
            response_model: None,
        }];
        for j in 0..8 {
            observations.push(TokenizerObservation {
                probe: Some(bank.probes[j].id.clone()),
                tokens: 10 + class.counts[j] as u64,
                response_model: None,
            });
        }
        let posterior = tokenizer_posterior(&observations).unwrap().unwrap();
        assert_eq!(posterior.classes[0].id, class.id);
        assert!(posterior.classes[0].exact > 0.5);
        assert_eq!(posterior.answered, 8);
        assert!(tokenizer_verdict(&posterior, &class.members[0]).is_ok());
        assert!(next_probes(Some(&posterior), &HashSet::new(), 3).unwrap().len() <= 3);
        assert!(probing_done(&posterior, 8));
    }

    #[test]
    fn no_posterior_without_baseline() {
        let bank = bank().unwrap();
        let observations = vec![TokenizerObservation {
            probe: Some(bank.probes[0].id.clone()),
            tokens: 20,
            response_model: None,
        }];
        assert!(tokenizer_posterior(&observations).unwrap().is_none());
    }
}
