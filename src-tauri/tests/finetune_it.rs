//! Phase 5 with the real sidecar and models (opt-in).
//!
//! The review history of a user is simulated from the eval fixtures: each
//! fixture becomes a document whose labelled spans the "reviewer" approved
//! (required and optional labels) and whose Layers 1–2 false positives the
//! reviewer rejected. The dataset split then holds out documents for the
//! base-vs-adapter comparison.
//!
//! * `finetune_trains_and_loads_adapter` (`QVAC_SIDECAR_IT=1`): trains one
//!   epoch on Qwen3-0.6B, evaluates, checks the run history and audit log
//!   carry no document text, loads the adapter for Layer 3, and checks the
//!   fallback to the base model for a broken and a tampered adapter.
//! * `finetune_measure` (`QVAULT_FT_EVAL=1`): the measurement behind
//!   docs/qvac-integration.md §13 — per model, base vs adapter on the
//!   held-out documents, training time and peak memory. Reports go to
//!   `QVAULT_EVAL_OUT` (default `target/eval`).
//!
//!   QVAC_SIDECAR_IT=1 QVAC_MODELS_DIR=/models cargo test --release --test finetune_it -- --nocapture --test-threads 1
//!   QVAULT_FT_EVAL=1 QVAC_MODELS_DIR=/models QVAULT_FT_MODELS=qwen3-0.6b-q8_0,qwen3-1.7b-q8_0 \
//!     QVAULT_EVAL_OUT=../eval/reports cargo test --release --test finetune_it finetune_measure -- --nocapture
#![cfg(not(any(target_os = "android", target_os = "ios")))]

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::json;

use app_lib::finetune::job::{Emit, JobState, Trainer};
use app_lib::finetune::{adapter, TrainParams};
use app_lib::llm::llm_scanner;
use app_lib::qvac::{QvacService, SidecarPaths};
use app_lib::storage::database::Database;

fn sidecar() -> SidecarPaths {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let program = std::env::var_os("QVAC_SIDECAR_BIN").map(PathBuf::from).unwrap_or_else(|| {
        manifest
            .join("binaries")
            .join(format!("qvac-sidecar-{}{}", env!("QVAULT_TARGET_TRIPLE"), std::env::consts::EXE_SUFFIX))
    });
    let worker = std::env::var_os("QVAC_SIDECAR_WORKER")
        .map(PathBuf::from)
        .unwrap_or_else(|| manifest.join("resources").join("qvac-worker").join("worker.js"));
    SidecarPaths::checked(program.clone(), worker.clone())
        .unwrap_or_else(|| panic!("sidecar not built: {:?} / {:?} (run `npm run sidecar:build`)", program, worker))
}

// ── simulated review history ─────────────────────────────────────────────

#[derive(Deserialize)]
struct Span {
    start: usize,
    end: usize,
    category: String,
    text: String,
}

#[derive(Deserialize)]
struct Page {
    text: String,
    spans: Vec<Span>,
}

#[derive(Deserialize)]
struct Fixture {
    id: String,
    pages: Vec<Page>,
}

fn fixtures() -> Vec<Fixture> {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../eval/fixtures");
    let mut files: Vec<PathBuf> =
        std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().path()).filter(|p| p.extension().map_or(false, |e| e == "json")).collect();
    files.sort();
    files.iter().map(|p| serde_json::from_slice(&std::fs::read(p).unwrap()).unwrap()).collect()
}

/// Every fixture as a fully reviewed document. Returns all label texts (to
/// check that none ends up in the audit log or run history).
fn simulate_history(db: &Database) -> Vec<String> {
    let mut texts = Vec::new();
    for fx in fixtures() {
        db.insert_document(&fx.id, &format!("{}.pdf", fx.id), "pdf", &format!("hash-{}", fx.id), fx.pages.len() as i32, "/sim").unwrap();
        for (pi, p) in fx.pages.iter().enumerate() {
            db.insert_document_page(&fx.id, pi as i32, &p.text).unwrap();
            for (k, s) in p.spans.iter().enumerate() {
                let id = format!("{}-{}-l{}", fx.id, pi, k);
                db.insert_redaction(&id, &fx.id, pi as i32, s.start as i32, s.end as i32, &s.text, "[X]", &s.category, "manual", 1.0).unwrap();
                db.update_redaction_status(&id, "approved", None).unwrap();
                texts.push(s.text.clone());
            }
            let l12 = app_lib::pipeline::run_pipeline_no_llm(&p.text, pi as u32, &["global", "us", "eu", "br", "de"]);
            for (k, e) in l12.iter().enumerate() {
                if p.spans.iter().any(|s| e.start < s.end && s.start < e.end) {
                    continue;
                }
                let id = format!("{}-{}-r{}", fx.id, pi, k);
                db.insert_redaction(&id, &fx.id, pi as i32, e.start as i32, e.end as i32, &e.text, "[X]", &e.category.to_string(), &e.layer, e.confidence).unwrap();
                db.update_redaction_status(&id, "rejected", None).unwrap();
            }
        }
    }
    texts
}

struct Env {
    dir: PathBuf,
    db: Database,
    svc: Arc<QvacService>,
    trainer: Trainer,
}

impl Drop for Env {
    fn drop(&mut self) {
        self.svc.shutdown();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn env(models: &Path, model: &str) -> Env {
    let dir = std::env::temp_dir().join(format!("qvault-ft-it-{}-{}", model, uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let db = Database::open(&dir.join("qvault.db")).unwrap();
    let svc = Arc::new(QvacService::new(&dir, Some(models), Some(sidecar())));
    svc.set_layer3(true, Some(model.into())).unwrap();
    svc.set_finetune_opt_in(true).unwrap();
    let trainer = Trainer::new(&dir, Arc::clone(&svc));
    Env { dir, db, svc, trainer }
}

/// Peak RSS (KiB) of this process's child tree, per phase (1 = training,
/// 2 = evaluating), sampled every 300 ms.
struct Mem {
    stop: Arc<AtomicBool>,
    phase: Arc<AtomicU8>,
    peaks: Arc<[AtomicU64; 3]>,
    handle: Option<std::thread::JoinHandle<()>>,
}

fn descendants_rss_kb(root: u32) -> u64 {
    let out = match std::process::Command::new("ps").args(["-A", "-o", "pid=,ppid=,rss="]).output() {
        Ok(o) => String::from_utf8_lossy(&o.stdout).to_string(),
        Err(_) => return 0,
    };
    let rows: Vec<(u32, u32, u64)> = out
        .lines()
        .filter_map(|l| {
            let mut it = l.split_whitespace();
            Some((it.next()?.parse().ok()?, it.next()?.parse().ok()?, it.next()?.parse().ok()?))
        })
        .collect();
    let mut set: BTreeSet<u32> = BTreeSet::new();
    set.insert(root);
    loop {
        let before = set.len();
        for (pid, ppid, _) in &rows {
            if set.contains(ppid) {
                set.insert(*pid);
            }
        }
        if set.len() == before {
            break;
        }
    }
    rows.iter().filter(|(pid, _, _)| *pid != root && set.contains(pid)).map(|r| r.2).sum()
}

impl Mem {
    fn start() -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let phase = Arc::new(AtomicU8::new(0));
        let peaks = Arc::new([AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)]);
        let (s, ph, pk) = (stop.clone(), phase.clone(), peaks.clone());
        let me = std::process::id();
        let handle = std::thread::spawn(move || {
            while !s.load(Ordering::Relaxed) {
                let kb = descendants_rss_kb(me);
                pk[ph.load(Ordering::Relaxed) as usize].fetch_max(kb, Ordering::Relaxed);
                std::thread::sleep(Duration::from_millis(300));
            }
        });
        Mem { stop, phase, peaks, handle: Some(handle) }
    }
    fn finish(mut self) -> [u64; 3] {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
        [0, 1, 2].map(|i| self.peaks[i].load(Ordering::Relaxed))
    }
}

fn emit_with(phase: Arc<AtomicU8>, log: Arc<Mutex<Vec<JobState>>>) -> Emit {
    Arc::new(move |s: &JobState| {
        phase.store(
            match s.stage.as_str() {
                "training" | "loading" => 1,
                "evaluating" => 2,
                _ => 0,
            },
            Ordering::Relaxed,
        );
        let mut l = log.lock().unwrap();
        let changed = l.last().map(|p| p.stage != s.stage || p.eval_set != s.eval_set || p.eval_model != s.eval_model).unwrap_or(true);
        if changed {
            eprintln!("  [{}] {} {:?} {:?}", s.kind, s.stage, s.eval_set, s.eval_model);
        }
        l.push(s.clone());
    })
}

fn models_dir() -> PathBuf {
    PathBuf::from(std::env::var("QVAC_MODELS_DIR").expect("QVAC_MODELS_DIR"))
}

// ── tests ────────────────────────────────────────────────────────────────

#[test]
fn finetune_trains_and_loads_adapter() {
    if std::env::var("QVAC_SIDECAR_IT").map(|v| v != "1").unwrap_or(true) {
        eprintln!("skipping: set QVAC_SIDECAR_IT=1 and QVAC_MODELS_DIR (with qwen3-0.6b-q8_0.gguf) to run");
        return;
    }
    let e = env(&models_dir(), "qwen3-0.6b-q8_0");
    let label_texts = simulate_history(&e.db);
    let ds = e.trainer.dataset(&e.db).unwrap();
    eprintln!("dataset: {}", serde_json::to_string(&ds.stats).unwrap());
    assert!(ds.ready(), "{:?}", ds.shortfalls());
    // Debugging aid (test only): write the simulated dataset somewhere.
    if let Ok(d) = std::env::var("QVAULT_FT_DUMP") {
        let d = PathBuf::from(d);
        std::fs::create_dir_all(&d).unwrap();
        app_lib::finetune::dataset::write_jsonl(&d.join("train.jsonl"), &ds.train).unwrap();
        app_lib::finetune::dataset::write_jsonl(&d.join("val.jsonl"), &ds.validation).unwrap();
        return;
    }

    let log = Arc::new(Mutex::new(Vec::new()));
    let t = Instant::now();
    let params = TrainParams { epochs: 1, ..Default::default() };
    let st = e.trainer.run_training(&e.db, &params, emit_with(Arc::new(AtomicU8::new(0)), log.clone())).unwrap();
    eprintln!("run: {:?} in {:.0}s; error {:?}", st.outcome, t.elapsed().as_secs_f64(), st.error);
    assert_eq!(st.stage, "done", "{:?}", st.error);
    let stages: BTreeSet<String> = log.lock().unwrap().iter().map(|s| s.stage.clone()).collect();
    assert!(stages.contains("training") && stages.contains("evaluating"), "{:?}", stages);
    let adapter_id = st.adapter_id.clone().unwrap();
    let ev = st.evaluation.clone().unwrap();
    let v = ev.validation.as_ref().expect("validation comparison");
    eprintln!(
        "validation: base F1 {:.3} R {:.3} -> adapter F1 {:.3} R {:.3}; passed={} warning={} {:?}",
        v.base.combined.f1, v.base.combined.recall, v.adapter.combined.f1, v.adapter.combined.recall, ev.passed, ev.synthetic_warning, ev.reasons
    );
    assert!(ev.synthetic.is_some());
    let m = e.svc.adapters.get(&adapter_id).unwrap();
    assert_eq!(m.origin, "trained");
    assert_eq!(m.evaluation.as_ref().unwrap().passed, ev.passed);
    assert_eq!(e.svc.active_adapter().is_some(), st.outcome.as_deref() == Some("activated"));
    // the work dir with the JSONL copies is gone
    assert!(!e.dir.join("finetune").join(&st.run_id).exists());

    // Run history and audit log: metadata only.
    let runs = e.db.get_finetune_runs(5).unwrap();
    assert_eq!(runs[0].status, "completed");
    let audit: Vec<String> = e
        .db
        .with_conn(|c| {
            let mut s = c.prepare("SELECT action || ' ' || COALESCE(details, '') FROM audit_log")?;
            let r = s.query_map([], |r| r.get::<_, String>(0))?.collect::<Result<Vec<_>, _>>();
            r
        })
        .unwrap();
    let runs_json = serde_json::to_string(&runs).unwrap();
    for t in label_texts.iter().filter(|t| t.chars().filter(|c| c.is_alphanumeric()).count() >= 6) {
        assert!(!runs_json.contains(t.as_str()), "run history contains document text");
        assert!(audit.iter().all(|a| !a.contains(t.as_str())), "audit log contains document text");
    }
    assert!(audit.iter().any(|a| a.starts_with("finetune_run status=completed")));

    // Layer 3 with the adapter (forced active for the test).
    e.svc.set_active_adapter(Some(adapter_id.clone())).unwrap();
    let session = e.svc.prepare_layer3().expect("layer 3");
    assert_eq!(session.adapter.as_ref().map(|a| a.id.as_str()), Some(adapter_id.as_str()));
    assert!(session.notice.is_none());
    assert_eq!(session.prompt, llm_scanner::PromptVersion::Lora);
    let rep = llm_scanner::scan(&session, "The tenant, Dana Holloway, signed the lease with Acme Holdings LLC.", 0, &[], None);
    eprintln!("adapter scan: {:?} failed_chunks={}", rep.entities.iter().map(|x| x.text.clone()).collect::<Vec<_>>(), rep.failed_chunks);
    assert!(rep.aborted.is_none());
    drop(session);
}

/// A LoRA GGUF that passes the import/manifest checks (LoRA header, qwen3).
/// With `bad_tensor`, it holds one unpaired, wrongly shaped tensor that
/// llama.cpp refuses; without, it has no tensors (which loads fine).
fn crafted_adapter(path: &Path, bad_tensor: bool) {
    let mut h = Vec::new();
    h.extend_from_slice(b"GGUF");
    h.extend_from_slice(&3u32.to_le_bytes());
    h.extend_from_slice(&(bad_tensor as u64).to_le_bytes());
    let kv: [(&str, &str); 3] = [("general.architecture", "qwen3"), ("general.type", "adapter"), ("adapter.type", "lora")];
    h.extend_from_slice(&(kv.len() as u64).to_le_bytes());
    for (k, v) in kv {
        h.extend_from_slice(&(k.len() as u64).to_le_bytes());
        h.extend_from_slice(k.as_bytes());
        h.extend_from_slice(&8u32.to_le_bytes());
        h.extend_from_slice(&(v.len() as u64).to_le_bytes());
        h.extend_from_slice(v.as_bytes());
    }
    if bad_tensor {
        let tname = "blk.0.attn_q.weight.lora_a";
        h.extend_from_slice(&(tname.len() as u64).to_le_bytes());
        h.extend_from_slice(tname.as_bytes());
        h.extend_from_slice(&2u32.to_le_bytes());
        h.extend_from_slice(&3u64.to_le_bytes());
        h.extend_from_slice(&8u64.to_le_bytes());
        h.extend_from_slice(&0u32.to_le_bytes()); // f32
        h.extend_from_slice(&0u64.to_le_bytes()); // offset
        while h.len() % 32 != 0 {
            h.push(0);
        }
        h.extend_from_slice(&[0u8; 3 * 8 * 4]);
    }
    std::fs::write(path, h).unwrap();
}

/// Graceful degradation: an adapter that cannot be loaded, or whose file
/// was changed, never stops Layer 3; the base model runs with a notice.
#[test]
fn adapter_failures_fall_back_to_the_base_model() {
    if std::env::var("QVAC_SIDECAR_IT").map(|v| v != "1").unwrap_or(true) {
        eprintln!("skipping: set QVAC_SIDECAR_IT=1 and QVAC_MODELS_DIR (with qwen3-0.6b-q8_0.gguf) to run");
        return;
    }
    let model = "qwen3-0.6b-q8_0";
    let e = env(&models_dir(), model);
    let cat = app_lib::qvac::catalog::find(model).unwrap();
    let manifest = |id: &str| adapter::Manifest {
        format: String::new(),
        format_version: 0,
        id: id.into(),
        name: id.into(),
        created_at: "2026-10-13T00:00:00Z".into(),
        base_model_id: model.into(),
        base_model_name: cat.name.into(),
        base_model_sha256: cat.sha256.into(),
        base_architecture: "qwen3".into(),
        adapter_sha256: String::new(),
        adapter_size: 0,
        prompt: "p5-lora".into(),
        origin: "trained".into(),
        imported_at: None,
        training: None,
        evaluation: None,
        reported_evaluation: None,
        app_version: "test".into(),
    };
    let sample = "The tenant, Dana Holloway, signed the lease with Acme Holdings LLC.";

    // A well-formed (empty) adapter loads and is used.
    let ok = e.dir.join("ok.gguf");
    crafted_adapter(&ok, false);
    e.svc.adapters.install(&ok, manifest("empty-adapter")).unwrap();
    e.svc.set_active_adapter(Some("empty-adapter".into())).unwrap();
    let session = e.svc.prepare_layer3().expect("layer 3");
    assert_eq!(session.adapter.as_ref().map(|a| a.id.as_str()), Some("empty-adapter"));
    assert_eq!(session.prompt, llm_scanner::PromptVersion::Lora);
    assert!(llm_scanner::scan(&session, sample, 0, &[], None).aborted.is_none());
    drop(session);

    // 1. Verifies, but the engine refuses to load it.
    let bad = e.dir.join("bad.gguf");
    crafted_adapter(&bad, true);
    e.svc.adapters.install(&bad, manifest("broken-adapter")).unwrap();
    e.svc.set_active_adapter(Some("broken-adapter".into())).unwrap();
    let session = e.svc.prepare_layer3().expect("falls back to the base model");
    eprintln!("fallback notice: {:?}", session.notice);
    assert!(session.adapter.is_none());
    assert!(session.notice.as_deref().unwrap_or("").contains("base model"));
    assert_eq!(session.prompt, llm_scanner::DEFAULT_PROMPT);
    let rep = llm_scanner::scan(&session, sample, 0, &[], None);
    assert!(rep.aborted.is_none(), "base model still runs");
    assert!(!rep.entities.is_empty());
    drop(session);
    assert!(e.svc.capabilities(false).adapter_notice.is_some());

    // 2. The file changed after install (checksum), in a new session.
    std::fs::write(e.svc.adapters.dir().join("empty-adapter").join(adapter::ADAPTER), b"tampered").unwrap();
    let fresh = Arc::new(QvacService::new(&e.dir, Some(&models_dir()), Some(sidecar())));
    fresh.set_active_adapter(Some("empty-adapter".into())).unwrap();
    let session = fresh.prepare_layer3().expect("falls back");
    eprintln!("tampered notice: {:?}", session.notice);
    assert!(session.adapter.is_none());
    assert!(session.notice.is_some());
    drop(session);
    fresh.shutdown();

    // 3. Made for another model: not applied.
    let mut other = manifest("other-base");
    other.base_model_sha256 = "0".repeat(64);
    e.svc.adapters.install(&ok_copy(&e.dir), other).unwrap();
    e.svc.set_active_adapter(Some("other-base".into())).unwrap();
    let session = e.svc.prepare_layer3().expect("falls back");
    assert!(session.adapter.is_none());
    assert!(session.notice.as_deref().unwrap_or("").contains("made for"));
}

fn ok_copy(dir: &Path) -> PathBuf {
    let p = dir.join("ok2.gguf");
    crafted_adapter(&p, false);
    p
}

#[derive(Default, Clone, serde::Serialize)]
struct ModelResult {
    model: String,
    params: serde_json::Value,
    dataset: serde_json::Value,
    validation_documents: Vec<String>,
    outcome: Option<String>,
    evaluation: Option<adapter::Evaluation>,
    train_ms: u64,
    total_ms: u64,
    peak_rss_training_mb: u64,
    peak_rss_evaluating_mb: u64,
    train_loss: Option<f64>,
    validation_loss: Option<f64>,
    adapter_bytes: u64,
    error: Option<String>,
}

fn pct(x: f64) -> String {
    format!("{:.1}", 100.0 * x)
}

#[test]
fn finetune_measure() {
    if std::env::var("QVAULT_FT_EVAL").map(|v| v != "1").unwrap_or(true) {
        eprintln!("skipping: set QVAULT_FT_EVAL=1 and QVAC_MODELS_DIR to run");
        return;
    }
    let models = std::env::var("QVAULT_FT_MODELS").unwrap_or_else(|_| "qwen3-0.6b-q8_0,qwen3-1.7b-q8_0".into());
    let epochs: u32 = std::env::var("QVAULT_FT_EPOCHS").ok().and_then(|v| v.parse().ok()).unwrap_or(TrainParams::default().epochs);
    let lr: f64 = std::env::var("QVAULT_FT_LR").ok().and_then(|v| v.parse().ok()).unwrap_or(TrainParams::default().learning_rate);
    let rank: u32 = std::env::var("QVAULT_FT_RANK").ok().and_then(|v| v.parse().ok()).unwrap_or(TrainParams::default().lora_rank);
    let tag = std::env::var("QVAULT_FT_TAG").unwrap_or_default();
    let params = TrainParams { epochs, learning_rate: lr, lora_rank: rank, lora_alpha: 2.0 * rank as f64, ..Default::default() };
    let mut results = Vec::new();
    for model in models.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        eprintln!("== {} ({:?})", model, params);
        let e = env(&models_dir(), model);
        simulate_history(&e.db);
        let ds = e.trainer.dataset(&e.db).unwrap();
        let mem = Mem::start();
        let log = Arc::new(Mutex::new(Vec::new()));
        let t = Instant::now();
        let st = e.trainer.run_training(&e.db, &params, emit_with(Arc::clone(&mem.phase), log)).unwrap();
        let total_ms = t.elapsed().as_millis() as u64;
        let peaks = mem.finish();
        // Optional: the trained adapter used with the default prompt (with
        // its worked examples) instead of the one it was trained on.
        if std::env::var("QVAULT_FT_ALT_PROMPT").is_ok() {
            if let Some(aid) = &st.adapter_id {
                let load = app_lib::qvac::AdapterLoad { id: aid.clone(), path: e.svc.adapters.adapter_path(aid).unwrap() };
                let mut s = e.svc.layer3_session(model, Some(load)).unwrap();
                s.prompt = llm_scanner::DEFAULT_PROMPT;
                let r = app_lib::finetune::evaluate::run(&ds.validation_pages, &s, &|_, _| {}, &|| false).unwrap();
                let m = r.metrics();
                eprintln!(
                    "ALT-PROMPT {} adapter + p3 held-out L1+2+3 P/R/F1 {:.1}/{:.1}/{:.1} L3 F1 {:.1}",
                    model, 100.0 * m.combined.precision, 100.0 * m.combined.recall, 100.0 * m.combined.f1, 100.0 * m.layer3.f1
                );
            }
        }
        let run = e.db.get_finetune_runs(1).unwrap().remove(0);
        let metrics = run.metrics.clone().unwrap_or_default();
        let r = ModelResult {
            model: model.into(),
            params: serde_json::to_value(&params).unwrap(),
            // After the measured token counts (the context actually used).
            dataset: if metrics["dataset"].is_null() { serde_json::to_value(&ds.stats).unwrap() } else { metrics["dataset"].clone() },
            validation_documents: ds.validation_documents.iter().cloned().collect(),
            outcome: st.outcome.clone(),
            evaluation: st.evaluation.clone(),
            train_ms: metrics["trainMs"].as_u64().unwrap_or(0),
            total_ms,
            peak_rss_training_mb: peaks[1] / 1024,
            peak_rss_evaluating_mb: peaks[2] / 1024,
            train_loss: metrics["trainLoss"].as_f64(),
            validation_loss: metrics["validationLoss"].as_f64(),
            adapter_bytes: st.adapter_id.as_ref().and_then(|a| e.svc.adapters.get(a)).map(|m| m.adapter_size).unwrap_or(0),
            error: st.error.clone(),
        };
        eprintln!("   {}", serde_json::to_string(&r).unwrap());
        results.push(r);
    }
    // report
    let mut md = String::from("# Phase 5: LoRA fine-tuning on a simulated review history\n\n");
    md.push_str("Generated by `cargo test --release --test finetune_it finetune_measure` (see docs/qvac-integration.md §13).\n\n");
    md.push_str("Review history: the 16 eval fixtures as fully reviewed documents (labels approved, Layers 1–2 false positives rejected). ");
    md.push_str("Held-out = the validation documents of the dataset split. The synthetic-set row is *not* independent here: it contains the training documents.\n\n");
    md.push_str("| model | epochs / lr / rank | train ex. (docs) | val ex. (docs, labels) | train time | peak RSS train / eval | held-out L1+2+3 P / R / F1: base → adapter | held-out Layer 3 F1: base → adapter | outcome |\n|---|---|---|---|---:|---|---|---|---|\n");
    for r in &results {
        let ev = r.evaluation.as_ref();
        let v = ev.and_then(|e| e.validation.as_ref());
        md.push_str(&format!(
            "| {} | {} / {} / {} | {} ({}) | {} ({}, {}) | {:.0} s | {} / {} MB | {} | {} | {} |\n",
            r.model,
            r.params["epochs"],
            r.params["learningRate"],
            r.params["loraRank"],
            r.dataset["trainExamples"],
            r.dataset["trainDocuments"],
            r.dataset["validationExamples"],
            r.dataset["validationDocuments"],
            r.dataset["validationLabels"],
            r.train_ms as f64 / 1000.0,
            r.peak_rss_training_mb,
            r.peak_rss_evaluating_mb,
            v.map(|c| format!(
                "{} / {} / {} → {} / {} / {}",
                pct(c.base.combined.precision), pct(c.base.combined.recall), pct(c.base.combined.f1),
                pct(c.adapter.combined.precision), pct(c.adapter.combined.recall), pct(c.adapter.combined.f1)
            ))
            .unwrap_or_else(|| "–".into()),
            v.map(|c| format!("{} → {}", pct(c.base.layer3.f1), pct(c.adapter.layer3.f1))).unwrap_or_else(|| "–".into()),
            r.outcome.clone().or(r.error.clone()).unwrap_or_default(),
        ));
    }
    md.push_str("\nHeld-out documents: ");
    md.push_str(&results.first().map(|r| r.validation_documents.join(", ")).unwrap_or_default());
    md.push('\n');
    let out = std::env::var("QVAULT_EVAL_OUT").map(PathBuf::from).unwrap_or_else(|_| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target/eval"));
    std::fs::create_dir_all(&out).unwrap();
    let name = if tag.is_empty() { "finetune".to_string() } else { format!("finetune-{}", tag) };
    std::fs::write(out.join(format!("{}.md", name)), &md).unwrap();
    std::fs::write(out.join(format!("{}.json", name)), serde_json::to_vec_pretty(&json!({"results": results})).unwrap()).unwrap();
    eprintln!("{}", md);
}

/// Ablation for §13: the base model with the adapter's prompt (no worked
/// examples) vs the default prompt, on the same held-out pages, without any
/// training. Separates the prompt's effect from the adapter's.
#[test]
fn finetune_prompt_ablation() {
    if std::env::var("QVAULT_FT_EVAL").map(|v| v != "1").unwrap_or(true) {
        eprintln!("skipping: set QVAULT_FT_EVAL=1 and QVAC_MODELS_DIR to run");
        return;
    }
    let models = std::env::var("QVAULT_FT_MODELS").unwrap_or_else(|_| "qwen3-0.6b-q8_0,qwen3-1.7b-q8_0".into());
    for model in models.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        let e = env(&models_dir(), model);
        simulate_history(&e.db);
        let ds = e.trainer.dataset(&e.db).unwrap();
        for prompt in [llm_scanner::DEFAULT_PROMPT, llm_scanner::PromptVersion::Lora] {
            let mut s = e.svc.layer3_session(model, None).unwrap();
            s.prompt = prompt;
            let r = app_lib::finetune::evaluate::run(&ds.validation_pages, &s, &|_, _| {}, &|| false).unwrap();
            let m = r.metrics();
            eprintln!(
                "ABLATION {} prompt={} held-out L1+2+3 P/R/F1 {:.1}/{:.1}/{:.1} L3 F1 {:.1} ({:.0}s)",
                model,
                prompt.id(),
                100.0 * m.combined.precision,
                100.0 * m.combined.recall,
                100.0 * m.combined.f1,
                100.0 * m.layer3.f1,
                r.seconds
            );
        }
    }
}
