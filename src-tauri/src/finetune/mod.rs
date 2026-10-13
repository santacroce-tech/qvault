//! Phase 5: opt-in local LoRA fine-tuning of the Layer 3 model on the
//! user's own review decisions. See docs/qvac-integration.md §13.
//!
//! * `dataset` – training/validation data from fully reviewed documents;
//! * `adapter` – adapter store, manifest, export/import with checks;
//! * `gguf` – GGUF metadata reader (adapter/base checks, trainability);
//! * `evaluate` – base vs adapter scoring with the eval harness rules;
//! * `store` – the review history from SQLite.

pub mod adapter;
pub mod dataset;
pub mod evaluate;
pub mod gguf;
pub mod store;
#[cfg(desktop)]
pub mod job;

use serde::Serialize;

use adapter::{Comparison, Evaluation};

/// Activation rule (§13.4): on the user's held-out documents, Layers 1+2+3
/// overlap F1 with the adapter must be strictly higher than with the base
/// model, and recall may not drop by more than this margin.
pub const RECALL_MARGIN: f64 = 0.01;
/// On the built-in synthetic set, a drop of F1 or recall by more than this
/// is a warning: the adapter is not activated automatically.
pub const SYNTHETIC_MARGIN: f64 = 0.01;

/// Apply the activation rule. `validation` is `None` when the user has no
/// held-out documents (an imported adapter on a fresh machine): the
/// synthetic set then decides, with the same rule.
pub fn decide(validation: Option<&Comparison>, synthetic: Option<&Comparison>) -> Evaluation {
    let mut reasons = Vec::new();
    let primary = validation.or(synthetic);
    match primary {
        None => reasons.push("notEvaluated".to_string()),
        Some(c) => {
            if c.adapter.combined.f1 <= c.base.combined.f1 {
                reasons.push("f1NotHigher".into());
            }
            if c.adapter.combined.recall < c.base.combined.recall - RECALL_MARGIN {
                reasons.push("recallDropped".into());
            }
        }
    }
    let synthetic_warning = match (validation, synthetic) {
        (Some(_), Some(s)) => {
            s.adapter.combined.f1 < s.base.combined.f1 - SYNTHETIC_MARGIN
                || s.adapter.combined.recall < s.base.combined.recall - SYNTHETIC_MARGIN
        }
        _ => false,
    };
    Evaluation {
        evaluated_at: chrono::Utc::now().to_rfc3339(),
        validation: validation.cloned(),
        synthetic: synthetic.cloned(),
        passed: reasons.is_empty(),
        synthetic_warning,
        reasons,
    }
}

/// Settings for one training run (defaults measured in §13.5).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TrainParams {
    pub epochs: u32,
    pub learning_rate: f64,
    pub lora_rank: u32,
    pub lora_alpha: f64,
    pub seed: u32,
}

impl Default for TrainParams {
    fn default() -> Self {
        TrainParams { epochs: 2, learning_rate: 1e-4, lora_rank: 8, lora_alpha: 16.0, seed: 42 }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use adapter::{Metrics, Prf};

    fn cmp(base: (f64, f64), ad: (f64, f64)) -> Comparison {
        let m = |(r, f1): (f64, f64)| Metrics { combined: Prf { precision: 0.9, recall: r, f1 }, ..Default::default() };
        Comparison { base: m(base), adapter: m(ad), ..Default::default() }
    }

    #[test]
    fn activation_rule() {
        // better F1, same recall: passes
        assert!(decide(Some(&cmp((0.90, 0.85), (0.90, 0.86))), None).passed);
        // equal F1 is not better
        let e = decide(Some(&cmp((0.90, 0.85), (0.90, 0.85))), None);
        assert_eq!(e.reasons, ["f1NotHigher"]);
        // better F1 bought with recall: refused
        let e = decide(Some(&cmp((0.90, 0.85), (0.88, 0.87))), None);
        assert_eq!(e.reasons, ["recallDropped"]);
        // within the margin: fine
        assert!(decide(Some(&cmp((0.90, 0.85), (0.895, 0.86))), None).passed);
        // synthetic regression: passes the rule but warns
        let e = decide(Some(&cmp((0.90, 0.85), (0.90, 0.86))), Some(&cmp((0.90, 0.88), (0.85, 0.86))));
        assert!(e.passed && e.synthetic_warning);
        // no user validation: the synthetic set decides
        assert!(!decide(None, Some(&cmp((0.90, 0.88), (0.85, 0.86)))).passed);
        assert_eq!(decide(None, None).reasons, ["notEvaluated"]);
    }
}
