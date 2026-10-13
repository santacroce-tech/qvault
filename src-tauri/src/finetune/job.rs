//! Training and evaluation runs (desktop). One run at a time.
//!
//! Train: dataset from the review history → JSONL in a private work dir
//! (deleted when the run ends, whatever the outcome) → QVAC LoRA fine-tune
//! of the Layer 3 model → adapter installed in the store → base model and
//! adapter scored on the user's held-out documents and on the built-in
//! synthetic set → activation rule (`super::decide`). A passing adapter
//! with no synthetic warning is activated; one with a warning is kept for
//! the user to confirm; a failing one is kept, marked, and cannot be
//! activated.
//!
//! Evaluate: the same comparison for an adapter already in the store (an
//! imported one must pass it on this machine before it can be activated).
//!
//! Audit log and run history: counts, durations and scores only.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use serde::Serialize;
use serde_json::{json, Value};

use super::adapter::{Comparison, Evaluation, Manifest, Training};
use super::dataset::{self, Dataset, EvalPage};
use super::evaluate::{self, RunError};
use super::{decide, gguf, store, TrainParams};
use crate::llm::llm_scanner::PromptVersion;
use crate::qvac::client::{CancelToken, QvacError};
use crate::qvac::{AdapterLoad, QvacService};
use crate::storage::database::Database;

/// What the UI shows while a run is going (and after it ended).
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct JobState {
    pub active: bool,
    pub run_id: String,
    /// train | evaluate
    pub kind: String,
    /// dataset | loading | training | evaluating | done | failed | cancelled
    pub stage: String,
    /// validation | synthetic (while evaluating)
    pub eval_set: Option<String>,
    /// base | adapter (while evaluating)
    pub eval_model: Option<String>,
    pub step: u64,
    pub total_steps: u64,
    pub epoch: u64,
    pub loss: Option<f64>,
    pub eta_ms: Option<u64>,
    pub page: usize,
    pub pages: usize,
    pub elapsed_ms: u64,
    pub adapter_id: Option<String>,
    /// activated | warning | rejected | kept (when done)
    pub outcome: Option<String>,
    pub evaluation: Option<Evaluation>,
    pub error: Option<String>,
}

pub type Emit = Arc<dyn Fn(&JobState) + Send + Sync>;

/// Conversations given to QVAC for its validation loss (informational).
const QVAC_VALIDATION_EXAMPLES: usize = 8;

pub struct Trainer {
    pub qvac: Arc<QvacService>,
    app_data: PathBuf,
    state: Arc<Mutex<JobState>>,
    cancel: Mutex<Option<CancelToken>>,
    busy: AtomicBool,
}

/// Trainability of a model file (architecture and quantisation).
pub fn trainable(path: &Path) -> Result<(), String> {
    let meta = gguf::read_meta(path)?;
    match gguf::untrainable_reason(&meta) {
        Some(r) => Err(r),
        None => Ok(()),
    }
}

struct Busy<'a>(&'a AtomicBool);
impl Drop for Busy<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// Removes the training work dir (the JSONL copies of document text) on
/// every exit path.
struct WorkDir(PathBuf);
impl Drop for WorkDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn prf_json(c: &Comparison) -> Value {
    json!({
        "pages": c.pages, "labels": c.labels,
        "baseF1": c.base.combined.f1, "adapterF1": c.adapter.combined.f1,
        "baseRecall": c.base.combined.recall, "adapterRecall": c.adapter.combined.recall,
        "basePrecision": c.base.combined.precision, "adapterPrecision": c.adapter.combined.precision,
        "baseL3F1": c.base.layer3.f1, "adapterL3F1": c.adapter.layer3.f1,
        "secondsBase": c.seconds_base, "secondsAdapter": c.seconds_adapter,
    })
}

fn audit_scores(e: &Evaluation) -> String {
    let f = |c: &Option<Comparison>, tag: &str| match c {
        Some(c) => format!(
            " {tag}_f1={:.4}->{:.4} {tag}_recall={:.4}->{:.4} {tag}_pages={}",
            c.base.combined.f1, c.adapter.combined.f1, c.base.combined.recall, c.adapter.combined.recall, c.pages
        ),
        None => String::new(),
    };
    format!("passed={} synthetic_warning={}{}{}", e.passed, e.synthetic_warning, f(&e.validation, "validation"), f(&e.synthetic, "synthetic"))
}

impl Trainer {
    pub fn new(app_data: &Path, qvac: Arc<QvacService>) -> Self {
        // Work dirs of a run interrupted by a crash or a quit.
        let _ = std::fs::remove_dir_all(app_data.join("finetune"));
        Self {
            qvac,
            app_data: app_data.to_path_buf(),
            state: Arc::new(Mutex::new(JobState::default())),
            cancel: Mutex::new(None),
            busy: AtomicBool::new(false),
        }
    }

    pub fn state(&self) -> JobState {
        self.state.lock().unwrap().clone()
    }

    pub fn is_running(&self) -> bool {
        self.busy.load(Ordering::SeqCst)
    }

    pub fn cancel(&self) -> bool {
        match self.cancel.lock().unwrap().as_ref() {
            Some(c) => {
                c.cancel();
                true
            }
            None => false,
        }
    }

    fn set(&self, emit: &Emit, f: impl FnOnce(&mut JobState)) {
        let snap = {
            let mut s = self.state.lock().unwrap();
            f(&mut s);
            s.clone()
        };
        emit(&snap);
    }

    /// The model training would use (the Layer 3 model) and whether it can
    /// be fine-tuned.
    pub fn base_model(&self) -> Result<(String, PathBuf), String> {
        let id = self.qvac.layer3_model().ok_or("no AI detection model is installed")?;
        let path = self.qvac.store.installed_path(&id).ok_or("the AI detection model is not installed")?;
        Ok((id, path))
    }

    /// Build the dataset from the review history (for the preview too).
    pub fn dataset(&self, db: &Database) -> Result<Dataset, String> {
        let docs = store::load_reviewed(db).map_err(|e| format!("database: {}", e))?;
        Ok(dataset::build(&docs))
    }

    fn begin(&self, kind: &str, emit: &Emit) -> Result<(String, CancelToken), String> {
        if self.busy.swap(true, Ordering::SeqCst) {
            return Err("a training or evaluation run is already in progress".into());
        }
        let run_id = uuid::Uuid::new_v4().to_string();
        let cancel = CancelToken::new();
        *self.cancel.lock().unwrap() = Some(cancel.clone());
        self.set(emit, |s| {
            *s = JobState { active: true, run_id: run_id.clone(), kind: kind.into(), stage: "dataset".into(), ..Default::default() }
        });
        Ok((run_id, cancel))
    }

    fn end(&self, emit: &Emit, f: impl FnOnce(&mut JobState)) {
        *self.cancel.lock().unwrap() = None;
        self.set(emit, |s| {
            s.active = false;
            f(s)
        });
    }

    /// Train, evaluate and (if the rule passes) activate. Blocking.
    pub fn run_training(&self, db: &Database, params: &TrainParams, emit: Emit) -> Result<JobState, String> {
        if !self.qvac.finetune_opt_in() {
            return Err("training on your documents is turned off".into());
        }
        let (base_id, base_path) = self.base_model()?;
        trainable(&base_path)?;
        let _exclusive = self.qvac.begin_exclusive()?;
        let (run_id, cancel) = self.begin("train", &emit)?;
        let _busy = Busy(&self.busy);
        let started = Instant::now();
        let _ = db.insert_finetune_run(&run_id, "train", &base_id);
        let result = self.train_inner(db, params, &emit, &run_id, &base_id, &base_path, &cancel, started);
        let elapsed = started.elapsed().as_millis() as u64;
        match result {
            Ok((adapter_id, outcome, evaluation, metrics)) => {
                let _ = db.finish_finetune_run(&run_id, "completed", Some(&outcome), Some(&adapter_id), &metrics);
                let _ = db.insert_audit_log(
                    None,
                    "finetune_run",
                    Some(&format!(
                        "status=completed base={} adapter={} outcome={} duration_ms={} train_examples={} validation_examples={} train_documents={} validation_documents={} train_ms={} {}",
                        base_id,
                        adapter_id,
                        outcome,
                        elapsed,
                        metrics["dataset"]["trainExamples"],
                        metrics["dataset"]["validationExamples"],
                        metrics["dataset"]["trainDocuments"],
                        metrics["dataset"]["validationDocuments"],
                        metrics["trainMs"],
                        audit_scores(&evaluation)
                    )),
                );
                if outcome == "activated" {
                    let _ = db.insert_audit_log(None, "adapter_activate", Some(&format!("adapter={} automatic=true", adapter_id)));
                }
                self.end(&emit, |s| {
                    s.stage = "done".into();
                    s.adapter_id = Some(adapter_id);
                    s.outcome = Some(outcome);
                    s.evaluation = Some(evaluation);
                    s.elapsed_ms = elapsed;
                });
            }
            Err(e) => {
                let cancelled = cancel.is_cancelled();
                let status = if cancelled { "cancelled" } else { "failed" };
                let _ = db.finish_finetune_run(&run_id, status, None, None, &json!({"durationMs": elapsed}));
                let _ = db.insert_audit_log(
                    None,
                    "finetune_run",
                    Some(&format!("status={} base={} duration_ms={}{}", status, base_id, elapsed, if cancelled { String::new() } else { format!(" reason={}", e.chars().take(200).collect::<String>()) })),
                );
                self.end(&emit, |s| {
                    s.stage = status.into();
                    s.error = (!cancelled).then_some(e);
                    s.elapsed_ms = elapsed;
                });
            }
        }
        Ok(self.state())
    }

    #[allow(clippy::too_many_arguments)]
    fn train_inner(
        &self,
        db: &Database,
        params: &TrainParams,
        emit: &Emit,
        run_id: &str,
        base_id: &str,
        base_path: &Path,
        cancel: &CancelToken,
        started: Instant,
    ) -> Result<(String, String, Evaluation, Value), String> {
        let mut ds = self.dataset(db)?;
        let not_ready = |ds: &Dataset| {
            format!(
                "not enough reviewed documents yet ({})",
                ds.shortfalls().iter().map(|s| format!("{} {}/{}", s.code, s.have, s.need)).collect::<Vec<_>>().join(", ")
            )
        };
        if !ds.ready() {
            return Err(not_ready(&ds));
        }
        // Size the training context from real token counts (QVAC pads each
        // conversation to the context length and skips longer ones).
        self.set(emit, |s| {
            s.stage = "preparing".into();
            s.page = 0;
            s.pages = ds.train.len() + ds.validation.len();
        });
        let counts = self.count_tokens(base_id, &ds, emit, cancel)?;
        ds.apply_token_counts(&counts);
        if !ds.ready() {
            return Err(not_ready(&ds));
        }
        let _ = db.insert_audit_log(
            None,
            "finetune_dataset",
            Some(&format!(
                "documents={} train_documents={} validation_documents={} train_examples={} validation_examples={} approved={} rejected={} context={}",
                ds.stats.documents_used,
                ds.stats.train_documents,
                ds.stats.validation_documents,
                ds.stats.train_examples,
                ds.stats.validation_examples,
                ds.stats.approved,
                ds.stats.rejected,
                ds.stats.context_length
            )),
        );
        // Work dir: JSONL copies of chunk text, private, removed on exit.
        let work = self.app_data.join("finetune").join(run_id);
        std::fs::create_dir_all(&work).map_err(|e| e.kind().to_string())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(self.app_data.join("finetune"), std::fs::Permissions::from_mode(0o700));
            let _ = std::fs::set_permissions(&work, std::fs::Permissions::from_mode(0o700));
        }
        let _work_guard = WorkDir(work.clone());
        let (train_p, val_p, out_p) = (work.join("train.jsonl"), work.join("validation.jsonl"), work.join("adapter.gguf"));
        dataset::write_jsonl(&train_p, &ds.train).map_err(|e| e.kind().to_string())?;
        // QVAC's own validation pass only reports a loss; every conversation
        // costs as much as a training step, so a few are enough. The real
        // comparison (all held-out pages) happens afterwards.
        let qvac_val: Vec<dataset::Example> = ds.validation.iter().take(QVAC_VALIDATION_EXAMPLES).cloned().collect();
        dataset::write_jsonl(&val_p, &qvac_val).map_err(|e| e.kind().to_string())?;
        if cancel.is_cancelled() {
            return Err("cancelled".into());
        }
        self.set(emit, |s| s.stage = "loading".into());
        let st = Arc::clone(&self.state);
        let emit2 = Arc::clone(emit);
        let on_event: crate::qvac::client::EventFn = Arc::new(move |d: &Value| {
            let snap = {
                let mut s = st_lock(&st);
                s.stage = "training".into();
                s.step = d.get("step").and_then(|v| v.as_u64()).unwrap_or(s.step);
                s.epoch = d.get("epoch").and_then(|v| v.as_u64()).unwrap_or(s.epoch);
                s.total_steps = d.get("totalBatches").and_then(|v| v.as_u64()).unwrap_or(s.total_steps);
                s.page = d.get("batch").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
                if d.get("isTrain").and_then(|v| v.as_bool()).unwrap_or(true) {
                    s.loss = d.get("loss").and_then(|v| v.as_f64()).or(s.loss);
                }
                s.eta_ms = d.get("etaMs").and_then(|v| v.as_u64());
                s.clone()
            };
            emit2(&snap);
        });
        let t_train = Instant::now();
        let r = self
            .qvac
            .finetune(base_id, &train_p, &val_p, &out_p, ds.stats.context_length, params, on_event, cancel.clone())
            .map_err(|e| match e {
                QvacError::Cancelled => "cancelled".to_string(),
                QvacError::Crashed => "the AI engine stopped during training (out of memory, or a dataset the engine could not use)".to_string(),
                other => other.to_string(),
            })?;
        let train_ms = t_train.elapsed().as_millis() as u64;
        let stats = r.get("stats").cloned().unwrap_or(Value::Null);
        // Install the adapter (not active yet).
        let base = self.qvac.base_models().into_iter().find(|b| b.id == base_id).ok_or("base model disappeared")?;
        let arch = gguf::read_meta(base_path)?.architecture().unwrap_or("").to_string();
        let adapter_id = uuid::Uuid::new_v4().to_string();
        let created = chrono::Utc::now();
        let manifest = Manifest {
            format: String::new(),
            format_version: 0,
            id: adapter_id.clone(),
            name: format!("{} · {} documents · {}", base.name, ds.stats.train_documents, created.format("%Y-%m-%d %H:%M")),
            created_at: created.to_rfc3339(),
            base_model_id: base.id.clone(),
            base_model_name: base.name.clone(),
            base_model_sha256: base.sha256.to_lowercase(),
            base_architecture: arch,
            adapter_sha256: String::new(),
            adapter_size: 0,
            prompt: PromptVersion::Lora.id().into(),
            origin: "trained".into(),
            imported_at: None,
            training: Some(Training {
                epochs: params.epochs,
                learning_rate: params.learning_rate,
                lora_rank: params.lora_rank,
                lora_alpha: params.lora_alpha,
                context_length: ds.stats.context_length,
                train_documents: ds.stats.train_documents,
                validation_documents: ds.stats.validation_documents,
                train_examples: ds.stats.train_examples,
                validation_examples: ds.stats.validation_examples,
                duration_ms: train_ms,
                train_loss: stats.get("train_loss").and_then(|v| v.as_f64()),
                validation_loss: stats.get("val_loss").and_then(|v| v.as_f64()),
            }),
            evaluation: None,
            reported_evaluation: None,
            app_version: env!("CARGO_PKG_VERSION").into(),
        };
        let manifest = self.qvac.adapters.install(&out_p, manifest).map_err(|e| e.to_string())?;
        // Evaluate on held-out documents + the synthetic set.
        let evaluation = self.compare(base_id, &manifest.id, Some(&ds.validation_pages), emit, cancel)?;
        let outcome = if evaluation.passed && !evaluation.synthetic_warning {
            "activated"
        } else if evaluation.passed {
            "warning"
        } else {
            "rejected"
        };
        let ev = evaluation.clone();
        self.qvac.adapters.update(&manifest.id, |m| m.evaluation = Some(ev)).map_err(|e| e.to_string())?;
        if outcome == "activated" {
            self.qvac.set_active_adapter(Some(manifest.id.clone()))?;
            // Layer 3 runs the model the adapter was trained for.
            let enabled = self.qvac.settings().layer3_enabled;
            self.qvac.set_layer3(enabled, Some(base_id.to_string()))?;
        }
        let metrics = json!({
            "dataset": ds.stats,
            "params": params,
            "trainMs": train_ms,
            "totalMs": started.elapsed().as_millis() as u64,
            "trainLoss": stats.get("train_loss"),
            "validationLoss": stats.get("val_loss"),
            "validation": evaluation.validation.as_ref().map(prf_json),
            "synthetic": evaluation.synthetic.as_ref().map(prf_json),
            "passed": evaluation.passed,
            "syntheticWarning": evaluation.synthetic_warning,
            "reasons": evaluation.reasons,
        });
        Ok((manifest.id, outcome.to_string(), evaluation, metrics))
    }

    /// Token count of every conversation (train, then validation), measured
    /// with the base model: system + user as rendered by the chat template,
    /// plus the answer's own tokens.
    fn count_tokens(&self, base_id: &str, ds: &Dataset, emit: &Emit, cancel: &CancelToken) -> Result<Vec<usize>, String> {
        let baseline = self.qvac.prompt_tokens(base_id, &[("user", ".")])? as usize;
        let all: Vec<&dataset::Example> = ds.train.iter().chain(ds.validation.iter()).collect();
        let mut out = Vec::with_capacity(all.len());
        for (i, e) in all.iter().enumerate() {
            if cancel.is_cancelled() {
                return Err("cancelled".into());
            }
            let msgs = crate::llm::llm_scanner::messages(PromptVersion::Lora, &e.chunk_text);
            let pairs: Vec<(&str, &str)> = msgs.iter().map(|(r, c)| (*r, c.as_str())).collect();
            let prompt = self.qvac.prompt_tokens(base_id, &pairs)? as usize;
            let answer = e.answer();
            let ans = (self.qvac.prompt_tokens(base_id, &[("user", answer.as_str())])? as usize).saturating_sub(baseline.saturating_sub(1));
            out.push(prompt + ans);
            self.set(emit, |s| s.page = i + 1);
        }
        Ok(out)
    }

    /// Base vs adapter on the held-out pages (if any) and the synthetic set.
    fn compare(
        &self,
        base_id: &str,
        adapter_id: &str,
        validation: Option<&[EvalPage]>,
        emit: &Emit,
        cancel: &CancelToken,
    ) -> Result<Evaluation, String> {
        let synthetic = evaluate::synthetic_pages();
        let adapter_path = self.qvac.adapters.verify(adapter_id).map_err(|e| e.to_string())?;
        let adapter = AdapterLoad { id: adapter_id.to_string(), path: adapter_path };
        let sets: Vec<(&str, &[EvalPage])> = match validation {
            Some(v) if !v.is_empty() => vec![("validation", v), ("synthetic", &synthetic)],
            _ => vec![("synthetic", &synthetic)],
        };
        let mut results: Vec<(String, Comparison)> = Vec::new();
        // One model instance at a time: all sets with the base, then all
        // with the adapter (so memory peaks at one instance).
        let mut runs: Vec<Vec<evaluate::Run>> = vec![Vec::new(), Vec::new()];
        for (mi, which) in ["base", "adapter"].iter().enumerate() {
            self.qvac.unload_llms();
            let session = self
                .qvac
                .layer3_session(base_id, if mi == 1 { Some(adapter.clone()) } else { None })
                .map_err(|e| if mi == 1 { format!("the adapter could not be loaded: {}", e) } else { e })?;
            for (name, pages) in &sets {
                self.set(emit, |s| {
                    s.stage = "evaluating".into();
                    s.eval_set = Some(name.to_string());
                    s.eval_model = Some(which.to_string());
                    s.page = 0;
                    s.pages = pages.len();
                });
                let st = &self.state;
                let progress = |done: usize, total: usize| {
                    let snap = {
                        let mut s = st_lock(st);
                        s.page = done;
                        s.pages = total;
                        s.clone()
                    };
                    emit(&snap);
                };
                let run = evaluate::run(pages, &session, &progress, &|| cancel.is_cancelled()).map_err(|e| match e {
                    RunError::Cancelled => "cancelled".to_string(),
                    RunError::Engine(r) => r,
                })?;
                runs[mi].push(run);
            }
        }
        self.qvac.unload_llms();
        for (i, (name, pages)) in sets.iter().enumerate() {
            let (b, a) = (&runs[0][i], &runs[1][i]);
            results.push((
                name.to_string(),
                Comparison {
                    pages: pages.len(),
                    labels: pages.iter().map(|p| p.labels.iter().filter(|l| !l.optional).count()).sum(),
                    base: b.metrics(),
                    adapter: a.metrics(),
                    seconds_base: b.seconds,
                    seconds_adapter: a.seconds,
                },
            ));
        }
        let get = |n: &str| results.iter().find(|(k, _)| k == n).map(|(_, c)| c.clone());
        Ok(decide(get("validation").as_ref(), get("synthetic").as_ref()))
    }

    /// Evaluate an adapter in the store on this machine. Blocking.
    pub fn run_evaluation(&self, db: &Database, adapter_id: &str, emit: Emit) -> Result<JobState, String> {
        let m = self.qvac.adapters.get(adapter_id).ok_or("adapter not found")?;
        let base = self
            .qvac
            .base_models()
            .into_iter()
            .find(|b| b.sha256.eq_ignore_ascii_case(&m.base_model_sha256))
            .ok_or_else(|| format!("the base model {} is not installed", m.base_model_name))?;
        let _exclusive = self.qvac.begin_exclusive()?;
        let (run_id, cancel) = self.begin("evaluate", &emit)?;
        let _busy = Busy(&self.busy);
        let started = Instant::now();
        let _ = db.insert_finetune_run(&run_id, "evaluate", &base.id);
        // The user's held-out documents, when they opted in and have enough.
        let validation: Option<Vec<EvalPage>> = if self.qvac.finetune_opt_in() {
            self.dataset(db).ok().filter(|d| d.ready()).map(|d| d.validation_pages)
        } else {
            None
        };
        let r = self.compare(&base.id, adapter_id, validation.as_deref(), &emit, &cancel);
        let elapsed = started.elapsed().as_millis() as u64;
        match r {
            Ok(evaluation) => {
                let ev = evaluation.clone();
                self.qvac.adapters.update(adapter_id, |m| m.evaluation = Some(ev)).map_err(|e| e.to_string())?;
                let outcome = if evaluation.passed { if evaluation.synthetic_warning { "warning" } else { "kept" } } else { "rejected" };
                let metrics = json!({
                    "totalMs": elapsed,
                    "validation": evaluation.validation.as_ref().map(prf_json),
                    "synthetic": evaluation.synthetic.as_ref().map(prf_json),
                    "passed": evaluation.passed,
                    "syntheticWarning": evaluation.synthetic_warning,
                    "reasons": evaluation.reasons,
                });
                let _ = db.finish_finetune_run(&run_id, "completed", Some(outcome), Some(adapter_id), &metrics);
                let _ = db.insert_audit_log(
                    None,
                    "adapter_evaluate",
                    Some(&format!("adapter={} base={} duration_ms={} {}", adapter_id, base.id, elapsed, audit_scores(&evaluation))),
                );
                self.end(&emit, |s| {
                    s.stage = "done".into();
                    s.adapter_id = Some(adapter_id.to_string());
                    s.outcome = Some(outcome.into());
                    s.evaluation = Some(evaluation);
                    s.elapsed_ms = elapsed;
                });
            }
            Err(e) => {
                let cancelled = cancel.is_cancelled();
                let status = if cancelled { "cancelled" } else { "failed" };
                let _ = db.finish_finetune_run(&run_id, status, None, Some(adapter_id), &json!({"durationMs": elapsed}));
                let _ = db.insert_audit_log(None, "adapter_evaluate", Some(&format!("adapter={} status={} duration_ms={}", adapter_id, status, elapsed)));
                self.end(&emit, |s| {
                    s.stage = status.into();
                    s.error = (!cancelled).then_some(e);
                    s.elapsed_ms = elapsed;
                });
            }
        }
        Ok(self.state())
    }

    /// May this adapter be activated? Evaluated here, passed the rule, and
    /// its base model installed. `confirm_warning` acknowledges a synthetic
    /// regression warning.
    pub fn check_activation(&self, adapter_id: &str, confirm_warning: bool) -> Result<String, String> {
        let m = self.qvac.adapters.get(adapter_id).ok_or("adapter not found")?;
        let ev = m.evaluation.as_ref().ok_or("evaluate this adapter on this computer before activating it")?;
        if !ev.passed {
            return Err("this adapter did not score better than the base model, so it cannot be activated".into());
        }
        if ev.synthetic_warning && !confirm_warning {
            return Err("confirm the warning about the built-in test set first".into());
        }
        let base = self
            .qvac
            .base_models()
            .into_iter()
            .find(|b| b.sha256.eq_ignore_ascii_case(&m.base_model_sha256))
            .ok_or_else(|| format!("the base model {} is not installed", m.base_model_name))?;
        Ok(base.id)
    }
}

fn st_lock(m: &Mutex<JobState>) -> std::sync::MutexGuard<'_, JobState> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}
