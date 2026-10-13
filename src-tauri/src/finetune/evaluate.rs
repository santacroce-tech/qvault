//! Score Layers 1+2+3 (and Layer 3 alone) on evaluation pages with the eval
//! harness's matching rules (`crate::scoring`), for the base model and for
//! an adapter. Two page sets are used: the user's held-out documents
//! (approved spans as labels) and the built-in synthetic set (the 16
//! eval/fixtures documents, bundled into the binary).

use std::time::Instant;

use serde::Deserialize;

use super::adapter::{Metrics, Prf};
use super::dataset::EvalPage;
use crate::llm::llm_scanner::{self, Layer3Engine};
use crate::scoring::{page_breakdown, Breakdown, Label, Prediction};

pub const JURISDICTIONS: [&str; 5] = ["global", "us", "eu", "br", "de"];

#[derive(Deserialize)]
struct FxSpan {
    start: usize,
    end: usize,
    category: String,
    #[serde(default)]
    optional: bool,
}

#[derive(Deserialize)]
struct FxPage {
    text: String,
    spans: Vec<FxSpan>,
}

#[derive(Deserialize)]
struct Fixture {
    id: String,
    pages: Vec<FxPage>,
}

const FIXTURES: &[&str] = &[
    include_str!("../../../eval/fixtures/en_court_complaint.json"),
    include_str!("../../../eval/fixtures/en_demand_letter.json"),
    include_str!("../../../eval/fixtures/en_demo_pdf.json"),
    include_str!("../../../eval/fixtures/en_eu_share_purchase.json"),
    include_str!("../../../eval/fixtures/en_garnishment_affidavit.json"),
    include_str!("../../../eval/fixtures/en_settlement_agreement.json"),
    include_str!("../../../eval/fixtures/en_traps_llc_agreement.json"),
    include_str!("../../../eval/fixtures/es_carta_requerimiento.json"),
    include_str!("../../../eval/fixtures/es_contrato_arrendamiento.json"),
    include_str!("../../../eval/fixtures/es_demanda_reclamacion.json"),
    include_str!("../../../eval/fixtures/holdout_en_intake_memo.json"),
    include_str!("../../../eval/fixtures/holdout_es_acta_junta.json"),
    include_str!("../../../eval/fixtures/holdout_pt_notificacao.json"),
    include_str!("../../../eval/fixtures/pt_contrato_prestacao.json"),
    include_str!("../../../eval/fixtures/pt_peticao_inicial.json"),
    include_str!("../../../eval/fixtures/pt_procuracao_portugal.json"),
];

/// The built-in synthetic eval set (all fixtures, all pages).
pub fn synthetic_pages() -> Vec<EvalPage> {
    FIXTURES
        .iter()
        .filter_map(|s| serde_json::from_str::<Fixture>(s).ok())
        .flat_map(|fx| {
            let id = fx.id;
            fx.pages.into_iter().enumerate().map(move |(i, p)| EvalPage {
                document: id.clone(),
                page: i as u32,
                labels: p
                    .spans
                    .into_iter()
                    .map(|s| Label { start: s.start, end: s.end, category: s.category, optional: s.optional })
                    .collect(),
                text: p.text,
            })
        })
        .collect()
}

pub fn prf(b: &Breakdown) -> Prf {
    Prf { precision: b.overlap.precision(), recall: b.overlap.recall(), f1: b.overlap.f1() }
}

#[derive(Debug, Clone, Default)]
pub struct Run {
    pub combined: Breakdown,
    pub layer3: Breakdown,
    pub seconds: f64,
    pub failed_chunks: usize,
}

impl Run {
    pub fn metrics(&self) -> Metrics {
        Metrics { combined: prf(&self.combined), layer3: prf(&self.layer3), covered_recall: self.combined.covered_recall() }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum RunError {
    Cancelled,
    /// The engine failed fatally (sidecar gone, model not loadable).
    Engine(String),
}

/// Run Layers 1+2 and Layer 3 (through `engine`) on every page and score.
/// `progress(done, total)` is called after each page; `cancelled()` is
/// checked between pages.
pub fn run(
    pages: &[EvalPage],
    engine: &dyn Layer3Engine,
    progress: &dyn Fn(usize, usize),
    cancelled: &dyn Fn() -> bool,
) -> Result<Run, RunError> {
    let started = Instant::now();
    let mut out = Run::default();
    for (i, p) in pages.iter().enumerate() {
        if cancelled() {
            return Err(RunError::Cancelled);
        }
        let l12 = crate::pipeline::run_pipeline_no_llm(&p.text, p.page, &JURISDICTIONS);
        // Layer 3 alone (as the harness scores it); the combined set then
        // drops Layer 3 detections that overlap Layers 1-2, as a scan does.
        let rep = llm_scanner::scan(engine, &p.text, p.page, &[], None);
        if let Some(reason) = rep.aborted {
            return Err(RunError::Engine(reason));
        }
        out.failed_chunks += rep.failed_chunks;
        let to_pred = |e: &crate::pipeline::types::PiiEntity| Prediction { start: e.start, end: e.end, category: e.category.to_string() };
        let l3: Vec<Prediction> = rep.entities.iter().map(to_pred).collect();
        let mut all: Vec<Prediction> = l12.iter().map(to_pred).collect();
        all.extend(l3.iter().filter(|x| !l12.iter().any(|e| x.start < e.end && e.start < x.end)).cloned());
        out.combined.add(&page_breakdown(&p.text, &p.labels, &all));
        out.layer3.add(&page_breakdown(&p.text, &p.labels, &l3));
        progress(i + 1, pages.len());
    }
    out.seconds = started.elapsed().as_secs_f64();
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::llm_scanner::Layer3Error;

    struct Fixed(&'static str);
    impl Layer3Engine for Fixed {
        fn complete(&self, _chunk: &str) -> Result<String, Layer3Error> {
            Ok(self.0.to_string())
        }
    }
    struct Dead;
    impl Layer3Engine for Dead {
        fn complete(&self, _chunk: &str) -> Result<String, Layer3Error> {
            Err(Layer3Error::Fatal("gone".into()))
        }
    }

    #[test]
    fn synthetic_set_is_bundled() {
        let pages = synthetic_pages();
        assert_eq!(pages.iter().map(|p| p.document.clone()).collect::<std::collections::BTreeSet<_>>().len(), 16);
        let labels = pages.iter().flat_map(|p| p.labels.iter()).filter(|l| !l.optional).count();
        assert_eq!(labels, 461, "matches eval/README.md");
        assert!(pages.iter().all(|p| p.labels.iter().all(|l| p.text.is_char_boundary(l.start) && l.end <= p.text.len())));
    }

    #[test]
    fn scores_layer3_and_combined() {
        let text = "The tenant Dana Holloway paid on time. Contact: dana@example.com.";
        let s = text.find("Dana Holloway").unwrap();
        let e = text.find("dana@example.com").unwrap();
        let page = EvalPage {
            document: "d".into(),
            page: 0,
            text: text.into(),
            labels: vec![
                Label { start: s, end: s + 13, category: "PersonName".into(), optional: false },
                Label { start: e, end: e + 16, category: "Email".into(), optional: false },
            ],
        };
        let none = run(&[page.clone()], &Fixed(r#"{"entities":[]}"#), &|_, _| {}, &|| false).unwrap();
        let name = run(&[page.clone()], &Fixed(r#"{"entities":[{"category":"PersonName","text":"Dana Holloway"}]}"#), &|_, _| {}, &|| false).unwrap();
        assert!(name.metrics().layer3.recall > none.metrics().layer3.recall);
        assert!(name.metrics().combined.recall >= none.metrics().combined.recall);
        assert_eq!(name.metrics().combined.recall, 1.0);
        assert_eq!(run(&[page.clone()], &Dead, &|_, _| {}, &|| false).err(), Some(RunError::Engine("gone".into())));
        assert_eq!(run(&[page], &Fixed("{}"), &|_, _| {}, &|| true).err(), Some(RunError::Cancelled));
    }
}
