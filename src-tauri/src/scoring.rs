//! Detection scoring shared by the eval harness (`tests/eval_harness.rs`,
//! eval/README.md "Scoring") and the in-app comparison of a fine-tuned
//! Layer 3 adapter against the base model (Phase 5).
//!
//! Matching ignores categories (a name redacted as a company is still
//! redacted); category agreement is reported as type accuracy.
//! * overlap (headline) – prediction and label share at least one byte;
//! * exact – same boundaries, ignoring surrounding whitespace and `.,;:`;
//! * covered (recall only) – every letter/digit of the label lies inside
//!   some prediction.
//! Optional labels never count as misses, and predictions that touch only
//! optional labels are neither true nor false positives.

use serde::{Deserialize, Serialize};

/// A labelled span (UTF-8 byte offsets into the page text).
#[derive(Debug, Clone, PartialEq)]
pub struct Label {
    pub start: usize,
    pub end: usize,
    pub category: String,
    pub optional: bool,
}

/// A predicted span.
#[derive(Debug, Clone, PartialEq)]
pub struct Prediction {
    pub start: usize,
    pub end: usize,
    pub category: String,
}

/// Recall uses label counts (labels found / labels); precision uses
/// prediction counts. They differ when one prediction covers two labels.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Score {
    pub labels: usize,
    pub labels_found: usize,
    pub preds: usize,
    pub preds_correct: usize,
}

pub fn ratio(a: usize, b: usize) -> f64 {
    if b == 0 { 1.0 } else { a as f64 / b as f64 }
}

impl Score {
    pub fn recall(&self) -> f64 {
        ratio(self.labels_found, self.labels)
    }
    pub fn precision(&self) -> f64 {
        ratio(self.preds_correct, self.preds)
    }
    pub fn f1(&self) -> f64 {
        let (p, r) = (self.precision(), self.recall());
        if p + r == 0.0 { 0.0 } else { 2.0 * p * r / (p + r) }
    }
    pub fn add(&mut self, o: &Score) {
        self.labels += o.labels;
        self.labels_found += o.labels_found;
        self.preds += o.preds;
        self.preds_correct += o.preds_correct;
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Breakdown {
    pub exact: Score,
    pub overlap: Score,
    /// labels / labels fully covered (letters and digits) by predictions
    pub covered: (usize, usize),
    /// labels found (overlap) / of those, found with the right category
    pub typed: (usize, usize),
}

impl Breakdown {
    pub fn add(&mut self, o: &Breakdown) {
        self.exact.add(&o.exact);
        self.overlap.add(&o.overlap);
        self.covered.0 += o.covered.0;
        self.covered.1 += o.covered.1;
        self.typed.0 += o.typed.0;
        self.typed.1 += o.typed.1;
    }
    pub fn covered_recall(&self) -> f64 {
        ratio(self.covered.1, self.covered.0)
    }
    pub fn type_accuracy(&self) -> f64 {
        ratio(self.typed.1, self.typed.0)
    }
}

const TRIM: &[char] = &[' ', '\t', '\n', '\r', '.', ',', ';', ':'];

pub fn trimmed(text: &str, start: usize, end: usize) -> (usize, usize) {
    let s = &text[start..end];
    let lead = s.len() - s.trim_start_matches(TRIM).len();
    let tail = s.trim_end_matches(TRIM).len();
    if tail <= lead {
        return (start, end);
    }
    (start + lead, start + tail)
}

pub fn overlaps(a: (usize, usize), b: (usize, usize)) -> bool {
    a.0 < b.1 && b.0 < a.1
}

pub fn alnum_covered(text: &str, span: (usize, usize), preds: &[(usize, usize)]) -> bool {
    text[span.0..span.1].char_indices().all(|(i, c)| {
        let at = span.0 + i;
        !c.is_alphanumeric() || preds.iter().any(|p| p.0 <= at && at < p.1)
    })
}

/// What scoring one label produced (for per-category / per-language
/// aggregation and miss lists).
#[derive(Debug, Clone)]
pub struct LabelOutcome {
    pub label: usize,
    pub breakdown: Breakdown,
    /// Nothing overlaps the label.
    pub missed: bool,
    /// Overlapped but not every letter/digit covered.
    pub partial: bool,
}

/// What scoring one prediction produced.
#[derive(Debug, Clone)]
pub struct PredOutcome {
    pub pred: usize,
    pub breakdown: Breakdown,
    /// Touches no label at all (a false positive).
    pub false_positive: bool,
}

/// Score one page: per-label and per-prediction contributions.
pub fn score_page(text: &str, labels: &[Label], preds: &[Prediction]) -> (Vec<LabelOutcome>, Vec<PredOutcome>) {
    let p_ranges: Vec<(usize, usize)> = preds.iter().map(|p| (p.start, p.end)).collect();
    let p_trim: Vec<(usize, usize)> = preds.iter().map(|p| trimmed(text, p.start, p.end)).collect();
    let mut lo = Vec::new();
    for (li, s) in labels.iter().enumerate() {
        if s.optional {
            continue;
        }
        let g = (s.start, s.end);
        let gt = trimmed(text, s.start, s.end);
        let hit_overlap: Vec<usize> = (0..preds.len()).filter(|&k| overlaps(p_ranges[k], g)).collect();
        let hit_exact = (0..preds.len()).any(|k| p_trim[k] == gt);
        let covered = alnum_covered(text, g, &p_ranges);
        let typed = hit_overlap.iter().any(|&k| preds[k].category == s.category);
        let mut b = Breakdown::default();
        b.exact.labels = 1;
        b.overlap.labels = 1;
        b.covered.0 = 1;
        if hit_exact {
            b.exact.labels_found = 1;
        }
        if !hit_overlap.is_empty() {
            b.overlap.labels_found = 1;
            b.typed = (1, typed as usize);
        }
        if covered {
            b.covered.1 = 1;
        }
        lo.push(LabelOutcome { label: li, breakdown: b, missed: hit_overlap.is_empty(), partial: !hit_overlap.is_empty() && !covered });
    }
    let mut po = Vec::new();
    for k in 0..preds.len() {
        let req_o = labels.iter().any(|s| !s.optional && overlaps((s.start, s.end), p_ranges[k]));
        let opt_o = labels.iter().any(|s| s.optional && overlaps((s.start, s.end), p_ranges[k]));
        let req_e = labels.iter().any(|s| !s.optional && trimmed(text, s.start, s.end) == p_trim[k]);
        let opt_e = labels.iter().any(|s| s.optional && trimmed(text, s.start, s.end) == p_trim[k]);
        let mut b = Breakdown::default();
        if req_o || !opt_o {
            b.overlap.preds = 1;
            b.overlap.preds_correct = req_o as usize;
        }
        if req_e || !(opt_e || (opt_o && !req_o)) {
            b.exact.preds = 1;
            b.exact.preds_correct = req_e as usize;
        }
        po.push(PredOutcome { pred: k, breakdown: b, false_positive: !req_o && !opt_o });
    }
    (lo, po)
}

/// Overall breakdown for one page.
pub fn page_breakdown(text: &str, labels: &[Label], preds: &[Prediction]) -> Breakdown {
    let (lo, po) = score_page(text, labels, preds);
    let mut b = Breakdown::default();
    for o in &lo {
        b.add(&o.breakdown);
    }
    for o in &po {
        b.add(&o.breakdown);
    }
    b
}

#[cfg(test)]
mod tests {
    use super::*;

    fn l(s: usize, e: usize, c: &str) -> Label {
        Label { start: s, end: e, category: c.into(), optional: false }
    }
    fn p(s: usize, e: usize, c: &str) -> Prediction {
        Prediction { start: s, end: e, category: c.into() }
    }

    #[test]
    fn overlap_exact_covered_and_optional() {
        let text = "Maria Santos paid Acme Ltd. on 1 May.";
        let mut labels = vec![l(0, 12, "PersonName"), l(18, 27, "CompanyName")];
        labels.push(Label { start: 31, end: 36, category: "Date".into(), optional: true });
        // partial name, exact company (trailing '.' trimmed), a hit on the optional date
        let preds = vec![p(6, 12, "PersonName"), p(18, 26, "PersonName"), p(31, 36, "Date")];
        let b = page_breakdown(text, &labels, &preds);
        assert_eq!(b.overlap.labels, 2);
        assert_eq!(b.overlap.labels_found, 2);
        assert_eq!(b.exact.labels_found, 1);
        assert_eq!(b.covered, (2, 1));
        assert_eq!(b.typed, (2, 1));
        // the optional-only prediction is ignored for precision
        assert_eq!(b.overlap.preds, 2);
        assert_eq!(b.overlap.preds_correct, 2);
        let (_, po) = score_page(text, &labels, &[p(13, 17, "PersonName")]);
        assert!(po[0].false_positive);
    }
}
