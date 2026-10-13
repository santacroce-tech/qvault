//! Local LoRA adapters for Layer 3 (Phase 5): storage, manifest, export
//! packages and the checks an imported package must pass.
//!
//! Layout: `<app data>/adapters/<id>/adapter.gguf` + `manifest.json`. Like
//! the rest of the app data this is **not encrypted**. An adapter is
//! derived from the user's documents and can reproduce fragments of them,
//! so it must be handled like the documents themselves.
//!
//! Export package (`.qvadapter`): a zip with exactly two stored entries,
//! `manifest.json` and `adapter.gguf`. Import checks, before anything is
//! written to the adapter store: package/entry size limits, exactly those
//! two names (no paths), manifest format/version, SHA-256 and size of the
//! adapter against the manifest, GGUF header (a LoRA adapter for the
//! manifest's architecture), and a locally installed base model with the
//! manifest's SHA-256 and the same architecture. An imported adapter is
//! never activated by the import; it must first be evaluated on this
//! machine (see `job`).

use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::gguf;

pub const FORMAT: &str = "qvault-lora-adapter";
pub const FORMAT_VERSION: u32 = 1;
pub const MANIFEST: &str = "manifest.json";
pub const ADAPTER: &str = "adapter.gguf";
pub const PACKAGE_EXT: &str = "qvadapter";
pub const MAX_ADAPTER_BYTES: u64 = 256 * 1024 * 1024;
pub const MAX_MANIFEST_BYTES: u64 = 64 * 1024;
pub const MAX_PACKAGE_BYTES: u64 = MAX_ADAPTER_BYTES + MAX_MANIFEST_BYTES + 64 * 1024;
const MAX_NAME_CHARS: usize = 100;

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Prf {
    pub precision: f64,
    pub recall: f64,
    pub f1: f64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Metrics {
    /// Layers 1+2+3 (what the reviewer sees), overlap matching.
    pub combined: Prf,
    /// Layer 3 alone, overlap matching.
    pub layer3: Prf,
    /// Layers 1+2+3, share of labels whose letters/digits are all covered.
    pub covered_recall: f64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Comparison {
    pub pages: usize,
    pub labels: usize,
    pub base: Metrics,
    pub adapter: Metrics,
    pub seconds_base: f64,
    pub seconds_adapter: f64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Evaluation {
    pub evaluated_at: String,
    /// The user's held-out documents (absent when there are none, e.g. an
    /// imported adapter on a machine without reviewed documents).
    pub validation: Option<Comparison>,
    /// The built-in synthetic eval set (eval/fixtures).
    pub synthetic: Option<Comparison>,
    /// The activation rule passed (see `job::decide`).
    pub passed: bool,
    /// The synthetic set regressed beyond the margin: never activated
    /// automatically, the user has to confirm.
    pub synthetic_warning: bool,
    /// Rule codes that failed (for the UI), e.g. "f1NotHigher".
    pub reasons: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Training {
    pub epochs: u32,
    pub learning_rate: f64,
    pub lora_rank: u32,
    pub lora_alpha: f64,
    pub context_length: usize,
    pub train_documents: usize,
    pub validation_documents: usize,
    pub train_examples: usize,
    pub validation_examples: usize,
    pub duration_ms: u64,
    pub train_loss: Option<f64>,
    pub validation_loss: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Manifest {
    pub format: String,
    pub format_version: u32,
    pub id: String,
    pub name: String,
    pub created_at: String,
    pub base_model_id: String,
    pub base_model_name: String,
    pub base_model_sha256: String,
    pub base_architecture: String,
    pub adapter_sha256: String,
    pub adapter_size: u64,
    /// Layer 3 prompt id the adapter was trained with (`p5-lora`).
    pub prompt: String,
    /// "trained" on this machine, or "imported".
    pub origin: String,
    #[serde(default)]
    pub imported_at: Option<String>,
    #[serde(default)]
    pub training: Option<Training>,
    /// Measured on this machine.
    #[serde(default)]
    pub evaluation: Option<Evaluation>,
    /// For imported adapters: the evaluation the exporting machine recorded
    /// (shown as "reported", never used for activation).
    #[serde(default)]
    pub reported_evaluation: Option<Evaluation>,
    pub app_version: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum AdapterError {
    Io(String),
    TooLarge(&'static str),
    BadPackage(String),
    ChecksumMismatch,
    NotALoraAdapter(String),
    BaseModelMissing { name: String, sha256: String },
    ArchitectureMismatch { adapter: String, base: String },
    NotFound,
}

impl std::fmt::Display for AdapterError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AdapterError::Io(e) => write!(f, "file error: {}", e),
            AdapterError::TooLarge(what) => write!(f, "{} is larger than allowed", what),
            AdapterError::BadPackage(r) => write!(f, "not a valid Qvault adapter package: {}", r),
            AdapterError::ChecksumMismatch => write!(f, "the adapter's SHA-256 does not match its manifest"),
            AdapterError::NotALoraAdapter(r) => write!(f, "the file is not a LoRA adapter: {}", r),
            AdapterError::BaseModelMissing { name, sha256 } => write!(
                f,
                "this adapter needs the base model \"{}\" (SHA-256 {}…), which is not installed",
                name,
                &sha256.get(..16).unwrap_or(sha256)
            ),
            AdapterError::ArchitectureMismatch { adapter, base } => {
                write!(f, "adapter architecture {} does not match the base model ({})", adapter, base)
            }
            AdapterError::NotFound => write!(f, "adapter not found"),
        }
    }
}

fn io(e: std::io::Error) -> AdapterError {
    AdapterError::Io(e.kind().to_string())
}

/// An installed model an adapter could be applied to.
#[derive(Debug, Clone)]
pub struct BaseModel {
    pub id: String,
    pub name: String,
    pub sha256: String,
    pub path: PathBuf,
}

/// What an import package contains, shown before anything is installed.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportPreview {
    pub name: String,
    pub created_at: String,
    pub origin: String,
    pub base_model_id: String,
    pub base_model_name: String,
    pub adapter_sha256: String,
    pub adapter_size: u64,
    pub app_version: String,
    pub training: Option<Training>,
    pub reported_evaluation: Option<Evaluation>,
}

pub fn sha256_file(path: &Path) -> Result<(String, u64), AdapterError> {
    let mut f = std::fs::File::open(path).map_err(io)?;
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    let mut buf = vec![0u8; 1 << 16];
    let mut n_total = 0u64;
    loop {
        let n = f.read(&mut buf).map_err(io)?;
        if n == 0 {
            break;
        }
        n_total += n as u64;
        ctx.update(&buf[..n]);
    }
    Ok((hex::encode(ctx.finish().as_ref()), n_total))
}

pub fn clean_name(s: &str) -> String {
    let t: String = s.chars().filter(|c| !c.is_control()).collect::<String>().trim().chars().take(MAX_NAME_CHARS).collect();
    if t.is_empty() { "Adapter".into() } else { t }
}

fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

/// Check an adapter file against an expected architecture.
pub fn check_adapter_file(path: &Path, architecture: &str) -> Result<(), AdapterError> {
    let meta = gguf::read_meta(path).map_err(AdapterError::NotALoraAdapter)?;
    if !meta.is_lora_adapter() {
        return Err(AdapterError::NotALoraAdapter("general.type/adapter.type is not adapter/lora".into()));
    }
    let arch = meta.architecture().unwrap_or("").to_string();
    if arch != architecture {
        return Err(AdapterError::ArchitectureMismatch { adapter: arch, base: architecture.into() });
    }
    Ok(())
}

pub struct AdapterStore {
    dir: PathBuf,
}

impl AdapterStore {
    pub fn new(app_data: &Path) -> Self {
        Self { dir: app_data.join("adapters") }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn adapter_dir(&self, id: &str) -> Result<PathBuf, AdapterError> {
        if !valid_id(id) {
            return Err(AdapterError::NotFound);
        }
        Ok(self.dir.join(id))
    }

    pub fn list(&self) -> Vec<Manifest> {
        let mut out: Vec<Manifest> = std::fs::read_dir(&self.dir)
            .map(|rd| {
                rd.filter_map(|e| e.ok())
                    .filter_map(|e| std::fs::read(e.path().join(MANIFEST)).ok())
                    .filter_map(|b| serde_json::from_slice::<Manifest>(&b).ok())
                    .filter(|m| valid_id(&m.id) && self.dir.join(&m.id).join(ADAPTER).is_file())
                    .collect()
            })
            .unwrap_or_default();
        out.sort_by(|a, b| b.created_at.cmp(&a.created_at));
        out
    }

    pub fn get(&self, id: &str) -> Option<Manifest> {
        let d = self.adapter_dir(id).ok()?;
        let m: Manifest = serde_json::from_slice(&std::fs::read(d.join(MANIFEST)).ok()?).ok()?;
        (m.id == id && d.join(ADAPTER).is_file()).then_some(m)
    }

    pub fn adapter_path(&self, id: &str) -> Option<PathBuf> {
        self.get(id).map(|m| self.dir.join(m.id).join(ADAPTER))
    }

    fn write_manifest(&self, m: &Manifest) -> Result<(), AdapterError> {
        let d = self.adapter_dir(&m.id)?;
        let tmp = d.join(format!("{}.tmp", MANIFEST));
        std::fs::write(&tmp, serde_json::to_vec_pretty(m).unwrap_or_default()).map_err(io)?;
        std::fs::rename(&tmp, d.join(MANIFEST)).map_err(io)
    }

    /// Move a freshly trained adapter into the store.
    pub fn install(&self, file: &Path, mut manifest: Manifest) -> Result<Manifest, AdapterError> {
        let (sha, size) = sha256_file(file)?;
        if size > MAX_ADAPTER_BYTES {
            return Err(AdapterError::TooLarge("adapter"));
        }
        check_adapter_file(file, &manifest.base_architecture)?;
        manifest.adapter_sha256 = sha;
        manifest.adapter_size = size;
        manifest.format = FORMAT.into();
        manifest.format_version = FORMAT_VERSION;
        let d = self.adapter_dir(&manifest.id)?;
        std::fs::create_dir_all(&d).map_err(io)?;
        if std::fs::rename(file, d.join(ADAPTER)).is_err() {
            std::fs::copy(file, d.join(ADAPTER)).map_err(io)?;
            let _ = std::fs::remove_file(file);
        }
        self.write_manifest(&manifest)?;
        Ok(manifest)
    }

    pub fn update<F: FnOnce(&mut Manifest)>(&self, id: &str, f: F) -> Result<Manifest, AdapterError> {
        let mut m = self.get(id).ok_or(AdapterError::NotFound)?;
        f(&mut m);
        m.id = id.to_string();
        self.write_manifest(&m)?;
        Ok(m)
    }

    pub fn delete(&self, id: &str) -> Result<(), AdapterError> {
        let d = self.adapter_dir(id)?;
        if !d.is_dir() {
            return Err(AdapterError::NotFound);
        }
        std::fs::remove_dir_all(d).map_err(io)
    }

    /// Re-check an installed adapter's SHA-256 against its manifest.
    pub fn verify(&self, id: &str) -> Result<PathBuf, AdapterError> {
        let m = self.get(id).ok_or(AdapterError::NotFound)?;
        let p = self.dir.join(&m.id).join(ADAPTER);
        let (sha, size) = sha256_file(&p)?;
        if sha != m.adapter_sha256 || size != m.adapter_size {
            return Err(AdapterError::ChecksumMismatch);
        }
        Ok(p)
    }

    /// Write an export package. The manifest travels with its evaluation.
    pub fn export(&self, id: &str, dest: &Path) -> Result<u64, AdapterError> {
        let m = self.get(id).ok_or(AdapterError::NotFound)?;
        let src = self.verify(id)?;
        let tmp = dest.with_extension(format!("{}.part", PACKAGE_EXT));
        {
            let f = std::fs::File::create(&tmp).map_err(io)?;
            let mut z = zip::ZipWriter::new(f);
            let opts = zip::write::FileOptions::default().compression_method(zip::CompressionMethod::Stored).large_file(false);
            z.start_file(MANIFEST, opts).map_err(|e| AdapterError::Io(e.to_string()))?;
            z.write_all(&serde_json::to_vec_pretty(&m).unwrap_or_default()).map_err(io)?;
            z.start_file(ADAPTER, opts).map_err(|e| AdapterError::Io(e.to_string()))?;
            let mut a = std::fs::File::open(&src).map_err(io)?;
            std::io::copy(&mut a, &mut z).map_err(io)?;
            z.finish().map_err(|e| AdapterError::Io(e.to_string()))?;
        }
        std::fs::rename(&tmp, dest).map_err(io)?;
        Ok(std::fs::metadata(dest).map_err(io)?.len())
    }

    /// Validate a package and extract its adapter to `staging` (inside the
    /// store's directory). Returns the manifest and the matching base model.
    fn open_package(
        &self,
        package: &Path,
        bases: &[BaseModel],
        staging: Option<&Path>,
    ) -> Result<(Manifest, BaseModel), AdapterError> {
        let len = std::fs::metadata(package).map_err(io)?.len();
        if len > MAX_PACKAGE_BYTES {
            return Err(AdapterError::TooLarge("package"));
        }
        let f = std::fs::File::open(package).map_err(io)?;
        let mut z = zip::ZipArchive::new(f).map_err(|e| AdapterError::BadPackage(e.to_string()))?;
        if z.len() != 2 {
            return Err(AdapterError::BadPackage(format!("expected 2 entries, found {}", z.len())));
        }
        let mut names = Vec::new();
        for i in 0..z.len() {
            let e = z.by_index(i).map_err(|e| AdapterError::BadPackage(e.to_string()))?;
            names.push(e.name().to_string());
        }
        names.sort();
        if names != [ADAPTER, MANIFEST] {
            return Err(AdapterError::BadPackage("unexpected entry names".into()));
        }
        // manifest
        let manifest: Manifest = {
            let e = z.by_name(MANIFEST).map_err(|e| AdapterError::BadPackage(e.to_string()))?;
            if e.size() > MAX_MANIFEST_BYTES {
                return Err(AdapterError::TooLarge("manifest"));
            }
            let mut b = Vec::new();
            e.take(MAX_MANIFEST_BYTES + 1).read_to_end(&mut b).map_err(io)?;
            if b.len() as u64 > MAX_MANIFEST_BYTES {
                return Err(AdapterError::TooLarge("manifest"));
            }
            serde_json::from_slice(&b).map_err(|e| AdapterError::BadPackage(format!("manifest: {}", e)))?
        };
        if manifest.format != FORMAT || manifest.format_version != FORMAT_VERSION {
            return Err(AdapterError::BadPackage("unknown manifest format or version".into()));
        }
        if manifest.adapter_size > MAX_ADAPTER_BYTES {
            return Err(AdapterError::TooLarge("adapter"));
        }
        if manifest.adapter_sha256.len() != 64 || !manifest.adapter_sha256.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(AdapterError::BadPackage("manifest has no valid adapter SHA-256".into()));
        }
        // base model present locally (by SHA-256)?
        let base = bases
            .iter()
            .find(|b| b.sha256.eq_ignore_ascii_case(&manifest.base_model_sha256))
            .cloned()
            .ok_or_else(|| AdapterError::BaseModelMissing {
                name: clean_name(&manifest.base_model_name),
                sha256: manifest.base_model_sha256.clone(),
            })?;
        let base_arch = gguf::read_meta(&base.path)
            .map_err(|e| AdapterError::Io(format!("base model: {}", e)))?
            .architecture()
            .unwrap_or("")
            .to_string();
        if base_arch != manifest.base_architecture {
            return Err(AdapterError::ArchitectureMismatch { adapter: manifest.base_architecture.clone(), base: base_arch });
        }
        // adapter: stream to a staging file with the size cap, hash as we go
        let staging_path = match staging {
            Some(p) => p.to_path_buf(),
            None => {
                std::fs::create_dir_all(&self.dir).map_err(io)?;
                self.dir.join(format!(".inspect-{}.gguf", uuid::Uuid::new_v4()))
            }
        };
        let result = (|| {
            let e = z.by_name(ADAPTER).map_err(|e| AdapterError::BadPackage(e.to_string()))?;
            if e.size() > MAX_ADAPTER_BYTES || e.size() != manifest.adapter_size {
                return Err(if e.size() > MAX_ADAPTER_BYTES {
                    AdapterError::TooLarge("adapter")
                } else {
                    AdapterError::ChecksumMismatch
                });
            }
            let mut out = std::fs::File::create(&staging_path).map_err(io)?;
            let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
            let mut limited = e.take(MAX_ADAPTER_BYTES + 1);
            let mut buf = vec![0u8; 1 << 16];
            let mut total = 0u64;
            loop {
                let n = limited.read(&mut buf).map_err(io)?;
                if n == 0 {
                    break;
                }
                total += n as u64;
                if total > MAX_ADAPTER_BYTES {
                    return Err(AdapterError::TooLarge("adapter"));
                }
                ctx.update(&buf[..n]);
                out.write_all(&buf[..n]).map_err(io)?;
            }
            out.sync_all().map_err(io)?;
            if total != manifest.adapter_size || hex::encode(ctx.finish().as_ref()) != manifest.adapter_sha256.to_lowercase() {
                return Err(AdapterError::ChecksumMismatch);
            }
            check_adapter_file(&staging_path, &manifest.base_architecture)
        })();
        if result.is_err() || staging.is_none() {
            let _ = std::fs::remove_file(&staging_path);
        }
        result.map(|_| (manifest, base))
    }

    /// Validate a package without installing it.
    pub fn inspect(&self, package: &Path, bases: &[BaseModel]) -> Result<ImportPreview, AdapterError> {
        let (m, base) = self.open_package(package, bases, None)?;
        Ok(ImportPreview {
            name: clean_name(&m.name),
            created_at: m.created_at.chars().take(40).collect(),
            origin: m.origin.chars().take(20).collect(),
            base_model_id: base.id,
            base_model_name: base.name,
            adapter_sha256: m.adapter_sha256.to_lowercase(),
            adapter_size: m.adapter_size,
            app_version: m.app_version.chars().take(20).collect(),
            training: m.training,
            reported_evaluation: m.evaluation.or(m.reported_evaluation),
        })
    }

    /// Validate and install a package under a new local id. Not activated.
    pub fn import(&self, package: &Path, bases: &[BaseModel]) -> Result<Manifest, AdapterError> {
        let id = uuid::Uuid::new_v4().to_string();
        let d = self.adapter_dir(&id)?;
        std::fs::create_dir_all(&d).map_err(io)?;
        let staging = d.join(ADAPTER);
        match self.open_package(package, bases, Some(&staging)) {
            Ok((m, base)) => {
                let manifest = Manifest {
                    format: FORMAT.into(),
                    format_version: FORMAT_VERSION,
                    id: id.clone(),
                    name: clean_name(&m.name),
                    created_at: m.created_at.chars().take(40).collect(),
                    base_model_id: base.id,
                    base_model_name: base.name,
                    base_model_sha256: base.sha256.to_lowercase(),
                    base_architecture: m.base_architecture,
                    adapter_sha256: m.adapter_sha256.to_lowercase(),
                    adapter_size: m.adapter_size,
                    prompt: crate::llm::llm_scanner::PromptVersion::Lora.id().into(),
                    origin: "imported".into(),
                    imported_at: Some(chrono::Utc::now().to_rfc3339()),
                    training: m.training,
                    evaluation: None,
                    reported_evaluation: m.evaluation.or(m.reported_evaluation),
                    app_version: m.app_version.chars().take(20).collect(),
                };
                if let Err(e) = self.write_manifest(&manifest) {
                    let _ = std::fs::remove_dir_all(&d);
                    return Err(e);
                }
                Ok(manifest)
            }
            Err(e) => {
                let _ = std::fs::remove_dir_all(&d);
                Err(e)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::finetune::gguf::tests::{build, lora_header};
    use crate::finetune::gguf::MetaValue;

    struct Env {
        dir: PathBuf,
        store: AdapterStore,
        base: BaseModel,
    }

    impl Drop for Env {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn env() -> Env {
        let dir = std::env::temp_dir().join(format!("qvault-adapters-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let base_path = dir.join("base.gguf");
        std::fs::write(
            &base_path,
            build(&[("general.architecture", MetaValue::Str("qwen3".into())), ("general.file_type", MetaValue::Int(7))], false),
        )
        .unwrap();
        let (sha, _) = sha256_file(&base_path).unwrap();
        Env {
            store: AdapterStore::new(&dir.join("app")),
            base: BaseModel { id: "qwen3-1.7b-q8_0".into(), name: "Qwen3 1.7B".into(), sha256: sha, path: base_path },
            dir,
        }
    }

    fn manifest(e: &Env, id: &str) -> Manifest {
        Manifest {
            format: FORMAT.into(),
            format_version: FORMAT_VERSION,
            id: id.into(),
            name: "Trained on 12 documents".into(),
            created_at: "2026-10-13T10:00:00Z".into(),
            base_model_id: e.base.id.clone(),
            base_model_name: e.base.name.clone(),
            base_model_sha256: e.base.sha256.clone(),
            base_architecture: "qwen3".into(),
            adapter_sha256: String::new(),
            adapter_size: 0,
            prompt: "p5-lora".into(),
            origin: "trained".into(),
            imported_at: None,
            training: None,
            evaluation: Some(Evaluation { passed: true, ..Default::default() }),
            reported_evaluation: None,
            app_version: "0.2.2".into(),
        }
    }

    fn installed(e: &Env, id: &str) -> Manifest {
        let f = e.dir.join(format!("{}.gguf", id));
        let mut body = lora_header("qwen3");
        body.extend_from_slice(&[7u8; 4096]);
        std::fs::write(&f, body).unwrap();
        e.store.install(&f, manifest(e, id)).unwrap()
    }

    fn write_zip(path: &Path, entries: &[(&str, &[u8])]) {
        let f = std::fs::File::create(path).unwrap();
        let mut z = zip::ZipWriter::new(f);
        for (n, b) in entries {
            z.start_file(*n, zip::write::FileOptions::default()).unwrap();
            z.write_all(b).unwrap();
        }
        z.finish().unwrap();
    }

    #[test]
    fn install_list_verify_delete() {
        let e = env();
        let m = installed(&e, "a1");
        assert_eq!(m.adapter_size, 4096 + lora_header("qwen3").len() as u64);
        assert_eq!(e.store.list().len(), 1);
        assert!(e.store.verify("a1").is_ok());
        std::fs::write(e.store.dir().join("a1").join(ADAPTER), b"tampered").unwrap();
        assert_eq!(e.store.verify("a1"), Err(AdapterError::ChecksumMismatch));
        assert!(e.store.get("../etc").is_none());
        e.store.delete("a1").unwrap();
        assert!(e.store.list().is_empty());
    }

    #[test]
    fn install_refuses_non_adapters() {
        let e = env();
        let f = e.dir.join("x.gguf");
        std::fs::write(&f, build(&[("general.architecture", MetaValue::Str("qwen3".into()))], false)).unwrap();
        assert!(matches!(e.store.install(&f, manifest(&e, "x")), Err(AdapterError::NotALoraAdapter(_))));
        std::fs::write(&f, lora_header("gemma3")).unwrap();
        assert!(matches!(e.store.install(&f, manifest(&e, "x")), Err(AdapterError::ArchitectureMismatch { .. })));
    }

    #[test]
    fn export_inspect_import_roundtrip() {
        let e = env();
        installed(&e, "a1");
        let pkg = e.dir.join("shared.qvadapter");
        e.store.export("a1", &pkg).unwrap();
        let p = e.store.inspect(&pkg, &[e.base.clone()]).unwrap();
        assert_eq!(p.base_model_id, e.base.id);
        assert!(p.reported_evaluation.unwrap().passed);
        assert_eq!(e.store.list().len(), 1, "inspect installs nothing");
        assert!(std::fs::read_dir(e.store.dir()).unwrap().all(|x| !x.unwrap().file_name().to_string_lossy().starts_with(".inspect")));
        let m = e.store.import(&pkg, &[e.base.clone()]).unwrap();
        assert_eq!(m.origin, "imported");
        assert!(m.evaluation.is_none(), "an import must be evaluated here before activation");
        assert!(m.reported_evaluation.is_some());
        assert_ne!(m.id, "a1");
        assert!(e.store.verify(&m.id).is_ok());
    }

    #[test]
    fn import_rejects_bad_packages() {
        let e = env();
        installed(&e, "a1");
        let pkg = e.dir.join("ok.qvadapter");
        e.store.export("a1", &pkg).unwrap();
        let bytes = |p: &Path, name: &str| {
            let mut z = zip::ZipArchive::new(std::fs::File::open(p).unwrap()).unwrap();
            let mut b = Vec::new();
            z.by_name(name).unwrap().read_to_end(&mut b).unwrap();
            b
        };
        let man = bytes(&pkg, MANIFEST);
        let ada = bytes(&pkg, ADAPTER);
        let bases = [e.base.clone()];

        // base model not installed
        assert!(matches!(e.store.inspect(&pkg, &[]), Err(AdapterError::BaseModelMissing { .. })));
        // tampered adapter
        let mut bad = ada.clone();
        let last = bad.len() - 1;
        bad[last] ^= 1;
        let p = e.dir.join("tampered.qvadapter");
        write_zip(&p, &[(MANIFEST, &man), (ADAPTER, &bad)]);
        assert_eq!(e.store.import(&p, &bases).err(), Some(AdapterError::ChecksumMismatch));
        // extra entry / path traversal / missing entry
        let p = e.dir.join("extra.qvadapter");
        write_zip(&p, &[(MANIFEST, &man), (ADAPTER, &ada), ("../evil.sh", b"x")]);
        assert!(matches!(e.store.import(&p, &bases), Err(AdapterError::BadPackage(_))));
        write_zip(&p, &[(MANIFEST, &man), ("../adapter.gguf", &ada)]);
        assert!(matches!(e.store.import(&p, &bases), Err(AdapterError::BadPackage(_))));
        // not a zip
        std::fs::write(&p, b"GGUF not a zip").unwrap();
        assert!(matches!(e.store.inspect(&p, &bases), Err(AdapterError::BadPackage(_))));
        // manifest of another format
        let mut m: serde_json::Value = serde_json::from_slice(&man).unwrap();
        m["format"] = "something-else".into();
        write_zip(&p, &[(MANIFEST, m.to_string().as_bytes()), (ADAPTER, &ada)]);
        assert!(matches!(e.store.import(&p, &bases), Err(AdapterError::BadPackage(_))));
        // oversized manifest
        let big = vec![b' '; (MAX_MANIFEST_BYTES + 10) as usize];
        write_zip(&p, &[(MANIFEST, &big), (ADAPTER, &ada)]);
        assert_eq!(e.store.import(&p, &bases).err(), Some(AdapterError::TooLarge("manifest")));
        // a declared size above the cap
        let mut m: serde_json::Value = serde_json::from_slice(&man).unwrap();
        m["adapterSize"] = (MAX_ADAPTER_BYTES + 1).into();
        write_zip(&p, &[(MANIFEST, m.to_string().as_bytes()), (ADAPTER, &ada)]);
        assert_eq!(e.store.import(&p, &bases).err(), Some(AdapterError::TooLarge("adapter")));
        // a valid checksum on a file that is not a LoRA adapter
        let not_lora = build(&[("general.architecture", MetaValue::Str("qwen3".into()))], false);
        let (sha, _) = {
            let t = e.dir.join("nl.gguf");
            std::fs::write(&t, &not_lora).unwrap();
            sha256_file(&t).unwrap()
        };
        let mut m: serde_json::Value = serde_json::from_slice(&man).unwrap();
        m["adapterSha256"] = sha.into();
        m["adapterSize"] = (not_lora.len() as u64).into();
        write_zip(&p, &[(MANIFEST, m.to_string().as_bytes()), (ADAPTER, &not_lora)]);
        assert!(matches!(e.store.import(&p, &bases), Err(AdapterError::NotALoraAdapter(_))));
        // nothing was left behind by the failed imports
        assert_eq!(e.store.list().len(), 1);
        assert_eq!(std::fs::read_dir(e.store.dir()).unwrap().count(), 1);
    }
}
