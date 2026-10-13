//! "Train detector on my documents" (Phase 5). Desktop only.
//!
//! Opt-in: nothing is read for training until the user turns it on; the
//! dataset preview, training and evaluation all refuse otherwise. Audit
//! lines carry ids, counts, durations and scores, never document text or
//! file paths chosen by the user.

use std::path::PathBuf;
use std::sync::Arc;

use serde::Serialize;
use tauri::{Emitter, Manager, State};

use crate::finetune::adapter::{ImportPreview, Manifest};
use crate::finetune::dataset::{self, DatasetStats, Sample, Shortfall};
use crate::finetune::job::{self, Emit, JobState, Trainer};
use crate::finetune::TrainParams;
use crate::storage::database::FinetuneRunRow;
use crate::AppState;

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Result<T, String> {
    tauri::async_runtime::spawn_blocking(f).await.map_err(|e| format!("task failed: {}", e))
}

fn trainer(state: &State<'_, AppState>) -> Arc<Trainer> {
    Arc::clone(&state.finetune)
}

fn emitter(app: &tauri::AppHandle) -> Emit {
    let app = app.clone();
    Arc::new(move |s: &JobState| {
        let _ = app.emit("finetune-progress", s);
    })
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AdapterInfo {
    #[serde(flatten)]
    pub manifest: Manifest,
    pub active: bool,
    /// Evaluated here, passed the activation rule, base model installed.
    pub activatable: bool,
    pub base_installed: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Minimums {
    pub documents: usize,
    pub validation_documents: usize,
    pub train_examples: usize,
    pub train_positive: usize,
    pub validation_labels: usize,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FinetuneStatus {
    pub opted_in: bool,
    pub job: JobState,
    pub base_model: Option<String>,
    pub base_model_name: Option<String>,
    /// Why the current Layer 3 model cannot be fine-tuned (None = it can).
    pub base_untrainable: Option<String>,
    pub active_adapter: Option<String>,
    pub adapter_notice: Option<String>,
    pub adapters: Vec<AdapterInfo>,
    pub runs: Vec<FinetuneRunRow>,
    pub minimums: Minimums,
    pub system_memory: Option<u64>,
}

#[tauri::command]
pub async fn ft_status(state: State<'_, AppState>) -> Result<FinetuneStatus, String> {
    let t = trainer(&state);
    let runs = state.db.get_finetune_runs(10).unwrap_or_default();
    blocking(move || {
        let qvac = &t.qvac;
        let active = qvac.active_adapter();
        let bases = qvac.base_models();
        let (base_model, base_model_name, base_untrainable) = match t.base_model() {
            Ok((id, path)) => {
                let name = bases.iter().find(|b| b.id == id).map(|b| b.name.clone());
                (Some(id), name, job::trainable(&path).err())
            }
            Err(e) => (None, None, Some(e)),
        };
        let adapters = qvac
            .adapters
            .list()
            .into_iter()
            .map(|m| {
                let base_installed = bases.iter().any(|b| b.sha256.eq_ignore_ascii_case(&m.base_model_sha256));
                let passed = m.evaluation.as_ref().map(|e| e.passed).unwrap_or(false);
                AdapterInfo { active: active.as_deref() == Some(m.id.as_str()), activatable: passed && base_installed, base_installed, manifest: m }
            })
            .collect();
        FinetuneStatus {
            opted_in: qvac.finetune_opt_in(),
            job: t.state(),
            base_model,
            base_model_name,
            base_untrainable,
            active_adapter: active,
            adapter_notice: qvac.adapter_notice(),
            adapters,
            runs,
            minimums: Minimums {
                documents: dataset::MIN_DOCUMENTS,
                validation_documents: dataset::MIN_VALIDATION_DOCUMENTS,
                train_examples: dataset::MIN_TRAIN_EXAMPLES,
                train_positive: dataset::MIN_TRAIN_POSITIVE,
                validation_labels: dataset::MIN_VALIDATION_LABELS,
            },
            system_memory: crate::qvac::system_memory_bytes(),
        }
    })
    .await
}

#[tauri::command]
pub async fn ft_set_opt_in(enabled: bool, state: State<'_, AppState>) -> Result<(), String> {
    let t = trainer(&state);
    if !enabled && t.is_running() {
        t.cancel();
    }
    t.qvac.set_finetune_opt_in(enabled)?;
    let _ = state.db.insert_audit_log(None, "finetune_opt_in", Some(&format!("enabled={}", enabled)));
    Ok(())
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DatasetPreview {
    pub stats: DatasetStats,
    pub shortfalls: Vec<Shortfall>,
    pub ready: bool,
    /// Excerpts of the user's own reviewed text: shown locally only.
    pub samples: Vec<Sample>,
}

#[tauri::command]
pub async fn ft_preview_dataset(state: State<'_, AppState>, app: tauri::AppHandle) -> Result<DatasetPreview, String> {
    let t = trainer(&state);
    if !t.qvac.finetune_opt_in() {
        return Err("training on your documents is turned off".into());
    }
    blocking(move || {
        let st = app.state::<AppState>();
        let ds = t.dataset(&st.db)?;
        Ok(DatasetPreview { shortfalls: ds.shortfalls(), ready: ds.ready(), samples: ds.samples(5), stats: ds.stats })
    })
    .await?
}

#[tauri::command]
pub async fn ft_start_training(epochs: Option<u32>, state: State<'_, AppState>, app: tauri::AppHandle) -> Result<(), String> {
    let t = trainer(&state);
    if t.is_running() {
        return Err("a training or evaluation run is already in progress".into());
    }
    let mut params = TrainParams::default();
    if let Some(e) = epochs {
        params.epochs = e.clamp(1, 6);
    }
    let emit = emitter(&app);
    std::thread::Builder::new()
        .name("qvault-finetune".into())
        .spawn(move || {
            let st = app.state::<AppState>();
            if let Err(e) = t.run_training(&st.db, &params, emit.clone()) {
                let mut s = t.state();
                s.active = false;
                s.stage = "failed".into();
                s.error = Some(e);
                emit(&s);
            }
        })
        .map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
pub async fn ft_cancel(state: State<'_, AppState>) -> Result<bool, String> {
    Ok(trainer(&state).cancel())
}

#[tauri::command]
pub async fn ft_evaluate_adapter(id: String, state: State<'_, AppState>, app: tauri::AppHandle) -> Result<(), String> {
    let t = trainer(&state);
    if t.is_running() {
        return Err("a training or evaluation run is already in progress".into());
    }
    let emit = emitter(&app);
    std::thread::Builder::new()
        .name("qvault-adapter-eval".into())
        .spawn(move || {
            let st = app.state::<AppState>();
            if let Err(e) = t.run_evaluation(&st.db, &id, emit.clone()) {
                let mut s = t.state();
                s.active = false;
                s.stage = "failed".into();
                s.error = Some(e);
                emit(&s);
            }
        })
        .map_err(|e| e.to_string())?;
    Ok(())
}

#[tauri::command]
pub async fn ft_activate_adapter(id: String, confirm_warning: Option<bool>, state: State<'_, AppState>) -> Result<(), String> {
    let t = trainer(&state);
    if t.is_running() {
        return Err("wait for the current run to finish".into());
    }
    let id2 = id.clone();
    let t2 = Arc::clone(&t);
    blocking(move || -> Result<(), String> {
        let base = t2.check_activation(&id2, confirm_warning.unwrap_or(false))?;
        let enabled = t2.qvac.settings().layer3_enabled;
        t2.qvac.set_layer3(enabled, Some(base))?;
        t2.qvac.set_active_adapter(Some(id2))
    })
    .await??;
    let _ = state.db.insert_audit_log(
        None,
        "adapter_activate",
        Some(&format!("adapter={} automatic=false confirmed_warning={}", id, confirm_warning.unwrap_or(false))),
    );
    Ok(())
}

/// One-click rollback to the base model.
#[tauri::command]
pub async fn ft_deactivate_adapter(state: State<'_, AppState>) -> Result<(), String> {
    let t = trainer(&state);
    let prev = t.qvac.active_adapter();
    let q = Arc::clone(&t.qvac);
    blocking(move || q.set_active_adapter(None)).await??;
    let _ = state.db.insert_audit_log(None, "adapter_deactivate", Some(&format!("adapter={}", prev.unwrap_or_else(|| "-".into()))));
    Ok(())
}

#[tauri::command]
pub async fn ft_delete_adapter(id: String, state: State<'_, AppState>) -> Result<(), String> {
    let t = trainer(&state);
    if t.is_running() {
        return Err("wait for the current run to finish".into());
    }
    let q = Arc::clone(&t.qvac);
    let id2 = id.clone();
    blocking(move || -> Result<(), String> {
        if q.active_adapter().as_deref() == Some(id2.as_str()) {
            q.set_active_adapter(None)?;
        }
        q.adapters.delete(&id2).map_err(|e| e.to_string())
    })
    .await??;
    let _ = state.db.insert_audit_log(None, "adapter_delete", Some(&format!("adapter={}", id)));
    Ok(())
}

#[tauri::command]
pub async fn ft_export_adapter(id: String, path: String, state: State<'_, AppState>) -> Result<u64, String> {
    let q = Arc::clone(&state.finetune.qvac);
    let id2 = id.clone();
    let mut dest = PathBuf::from(path);
    if dest.extension().map(|e| e != crate::finetune::adapter::PACKAGE_EXT).unwrap_or(true) {
        dest.set_extension(crate::finetune::adapter::PACKAGE_EXT);
    }
    let size = blocking(move || q.adapters.export(&id2, &dest).map_err(|e| e.to_string())).await??;
    let _ = state.db.insert_audit_log(None, "adapter_export", Some(&format!("adapter={} size={}", id, size)));
    Ok(size)
}

/// Check a package and show what it is. Installs nothing.
#[tauri::command]
pub async fn ft_inspect_adapter(path: String, state: State<'_, AppState>) -> Result<ImportPreview, String> {
    let q = Arc::clone(&state.finetune.qvac);
    blocking(move || {
        let bases = q.base_models();
        q.adapters.inspect(&PathBuf::from(path), &bases).map_err(|e| e.to_string())
    })
    .await?
}

/// Install a checked package (not activated; evaluate it first).
#[tauri::command]
pub async fn ft_import_adapter(path: String, state: State<'_, AppState>) -> Result<Manifest, String> {
    let q = Arc::clone(&state.finetune.qvac);
    let m = blocking(move || {
        let bases = q.base_models();
        q.adapters.import(&PathBuf::from(path), &bases).map_err(|e| e.to_string())
    })
    .await??;
    let _ = state.db.insert_audit_log(
        None,
        "adapter_import",
        Some(&format!("adapter={} base={} sha256={} size={}", m.id, m.base_model_id, &m.adapter_sha256[..16.min(m.adapter_sha256.len())], m.adapter_size)),
    );
    Ok(m)
}
