//! Training data for the Layer 3 adapter, built from the user's own review
//! decisions (Phase 5).
//!
//! * Only **fully reviewed** documents are used: every detection approved or
//!   rejected, none pending. A page whose approved items cannot be placed
//!   in its text is dropped (its answer would be incomplete).
//! * The unit is the Layer 3 chunk (same 150-word / 20-overlap chunking as
//!   inference). The target answer is every approved item inside the chunk,
//!   in the JSON shape the constrained decoder produces; rejected detections
//!   are absent from the answer, which is what teaches the model to skip
//!   them. Chunks with no approved item teach `{"entities":[]}`.
//! * The split is **by document** (grouped by file hash, so the same file
//!   uploaded twice lands on one side), deterministic (SHA-256 order), and a
//!   training chunk whose text also occurs in validation is dropped.
//! * Nothing here logs or audits text. The JSONL files are written only for
//!   the duration of a training run (see `job`).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::Write;
use std::path::Path;

use serde::Serialize;
use serde_json::json;

use crate::llm::llm_scanner::{self, PromptVersion};
use crate::scoring::Label;

/// Minimums before training is offered (see docs/qvac-integration.md §13).
pub const MIN_DOCUMENTS: usize = 6;
pub const MIN_VALIDATION_DOCUMENTS: usize = 2;
pub const MIN_TRAIN_EXAMPLES: usize = 30;
pub const MIN_TRAIN_POSITIVE: usize = 15;
pub const MIN_VALIDATION_LABELS: usize = 20;
/// Share of document groups held out for validation (at least
/// [`MIN_VALIDATION_DOCUMENTS`]).
pub const VALIDATION_SHARE: f64 = 0.2;
/// The constrained answer allows at most 40 items (llm_scanner schema).
const MAX_ITEMS: usize = 40;
/// Conservative token estimate: bytes / 2.5 plus the chat template. QVAC
/// skips conversations longer than the context and aborts the process when
/// it skips them all, so the context is sized from this estimate with a
/// margin, and anything above the hard cap is dropped here.
pub const MAX_CONTEXT: usize = 2048;
const TEMPLATE_TOKENS: usize = 48;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Approved,
    Rejected,
    Pending,
}

impl Status {
    pub fn parse(s: &str) -> Status {
        match s {
            "approved" => Status::Approved,
            "rejected" => Status::Rejected,
            _ => Status::Pending,
        }
    }
}

/// One review decision (a row of `redactions`).
#[derive(Debug, Clone)]
pub struct Decision {
    pub start: usize,
    pub end: usize,
    pub text: String,
    pub category: String,
    pub status: Status,
}

#[derive(Debug, Clone)]
pub struct ReviewedPage {
    pub page: u32,
    pub text: String,
    pub decisions: Vec<Decision>,
}

#[derive(Debug, Clone)]
pub struct ReviewedDocument {
    pub id: String,
    /// Groups copies of the same file for the split (falls back to the id).
    pub file_hash: String,
    pub pages: Vec<ReviewedPage>,
}

/// A page used for evaluation: its text and the approved spans as labels.
#[derive(Debug, Clone)]
pub struct EvalPage {
    pub document: String,
    pub page: u32,
    pub text: String,
    pub labels: Vec<Label>,
}

/// One SFT conversation.
#[derive(Debug, Clone)]
pub struct Example {
    pub document: String,
    pub chunk_text: String,
    /// (text, category) in answer order.
    pub items: Vec<(String, String)>,
    pub est_tokens: usize,
}

impl Example {
    /// The answer in the key order the constrained decoder emits (the order
    /// of the response schema's properties as serialised).
    pub fn answer(&self) -> String {
        let keys = item_keys();
        let ents: Vec<serde_json::Value> = self
            .items
            .iter()
            .map(|(t, c)| {
                let mut m = serde_json::Map::new();
                for k in &keys {
                    let v = if k == "text" { t } else { c };
                    m.insert(k.clone(), serde_json::Value::String(v.clone()));
                }
                serde_json::Value::Object(m)
            })
            .collect();
        json!({"entities": ents}).to_string()
    }

    /// `{"messages":[system, user, assistant]}` — QVAC's SFT format.
    pub fn to_jsonl(&self) -> String {
        let msgs: Vec<_> = llm_scanner::messages(PromptVersion::Lora, &self.chunk_text)
            .into_iter()
            .map(|(role, content)| json!({"role": role, "content": content}))
            .chain(std::iter::once(json!({"role": "assistant", "content": self.answer()})))
            .collect();
        json!({ "messages": msgs }).to_string()
    }
}

/// Counts shown in the preview and recorded (as numbers only) per run.
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct DatasetStats {
    pub documents_total: usize,
    pub documents_used: usize,
    pub documents_pending: usize,
    pub documents_unreviewed: usize,
    pub pages_dropped_unplaceable: usize,
    pub approved: usize,
    pub rejected: usize,
    pub train_documents: usize,
    pub validation_documents: usize,
    pub train_examples: usize,
    pub train_positive: usize,
    pub validation_examples: usize,
    pub validation_labels: usize,
    pub duplicates_dropped: usize,
    pub too_long_dropped: usize,
    pub by_category: BTreeMap<String, usize>,
    pub context_length: usize,
}

/// A preview item: a short excerpt and what the model will learn to return.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Sample {
    pub excerpt: String,
    pub items: Vec<SampleItem>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SampleItem {
    pub text: String,
    pub category: String,
}

/// What is missing before training can start (stable codes for the UI).
#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Shortfall {
    pub code: &'static str,
    pub have: usize,
    pub need: usize,
}

#[derive(Debug, Clone)]
pub struct Dataset {
    pub train: Vec<Example>,
    pub validation: Vec<Example>,
    pub validation_pages: Vec<EvalPage>,
    pub train_documents: BTreeSet<String>,
    pub validation_documents: BTreeSet<String>,
    pub stats: DatasetStats,
}

impl Dataset {
    pub fn shortfalls(&self) -> Vec<Shortfall> {
        let s = &self.stats;
        let mut out = Vec::new();
        let mut need = |code, have, need| {
            if have < need {
                out.push(Shortfall { code, have, need });
            }
        };
        need("documents", s.documents_used, MIN_DOCUMENTS);
        need("validationDocuments", s.validation_documents, MIN_VALIDATION_DOCUMENTS);
        need("trainExamples", s.train_examples, MIN_TRAIN_EXAMPLES);
        need("trainPositive", s.train_positive, MIN_TRAIN_POSITIVE);
        need("validationLabels", s.validation_labels, MIN_VALIDATION_LABELS);
        out
    }

    pub fn ready(&self) -> bool {
        self.shortfalls().is_empty()
    }

    /// Up to `n` training samples for the preview (excerpts shortened).
    pub fn samples(&self, n: usize) -> Vec<Sample> {
        let mut picked: Vec<&Example> = self.train.iter().filter(|e| !e.items.is_empty()).take(n.saturating_sub(1)).collect();
        if let Some(neg) = self.train.iter().find(|e| e.items.is_empty()) {
            picked.push(neg);
        }
        picked
            .into_iter()
            .map(|e| Sample {
                excerpt: excerpt(&e.chunk_text, 320),
                items: e.items.iter().map(|(t, c)| SampleItem { text: t.clone(), category: c.clone() }).collect(),
            })
            .collect()
    }
}

fn item_keys() -> Vec<String> {
    llm_scanner::response_schema()["properties"]["entities"]["items"]["properties"]
        .as_object()
        .map(|o| o.keys().cloned().collect())
        .unwrap_or_else(|| vec!["category".into(), "text".into()])
}

fn excerpt(s: &str, max_chars: usize) -> String {
    let flat: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max_chars {
        flat
    } else {
        format!("{}…", flat.chars().take(max_chars).collect::<String>())
    }
}

fn normalized(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase()
}

fn sha_u64(s: &str) -> [u8; 32] {
    let d = ring::digest::digest(&ring::digest::SHA256, s.as_bytes());
    d.as_ref().try_into().unwrap()
}

/// Token estimate for one conversation (deliberately high).
pub fn estimate_tokens(chunk_text: &str, answer: &str) -> usize {
    let bytes: usize = llm_scanner::messages(PromptVersion::Lora, chunk_text).iter().map(|(_, c)| c.len()).sum::<usize>() + answer.len();
    (bytes as f64 / 2.5).ceil() as usize + TEMPLATE_TOKENS
}

/// Where each approved decision sits in the page text. `None` when one of
/// them cannot be placed (the page is then not used).
fn place_approved(page: &ReviewedPage) -> Option<Vec<(usize, usize, String)>> {
    let text = &page.text;
    let mut out: Vec<(usize, usize, String)> = Vec::new();
    for d in page.decisions.iter().filter(|d| d.status == Status::Approved) {
        let want = d.text.trim();
        if want.is_empty() {
            continue;
        }
        let at_offsets = d.end <= text.len()
            && d.start < d.end
            && text.is_char_boundary(d.start)
            && text.is_char_boundary(d.end)
            && text[d.start..d.end].trim() == want;
        if at_offsets {
            let lead = text[d.start..d.end].len() - text[d.start..d.end].trim_start().len();
            out.push((d.start + lead, d.start + lead + want.len(), d.category.clone()));
            continue;
        }
        // Offsets from another text version (e.g. a manual selection):
        // every exact occurrence of the approved string, or give up.
        let hits: Vec<(usize, usize)> = text.match_indices(want).map(|(i, m)| (i, i + m.len())).collect();
        if hits.is_empty() {
            return None;
        }
        out.extend(hits.into_iter().map(|(s, e)| (s, e, d.category.clone())));
    }
    out.sort_by_key(|x| (x.0, std::cmp::Reverse(x.1)));
    // Drop spans nested in a longer one (e.g. a re-scan stored both).
    let mut kept: Vec<(usize, usize, String)> = Vec::new();
    for x in out {
        if let Some(last) = kept.last() {
            if x.0 >= last.0 && x.1 <= last.1 {
                continue;
            }
        }
        kept.push(x);
    }
    Some(kept)
}

/// Build the dataset from reviewed documents.
pub fn build(docs: &[ReviewedDocument]) -> Dataset {
    let mut stats = DatasetStats { documents_total: docs.len(), ..Default::default() };

    // 1. eligible documents and their placed labels
    struct Usable<'a> {
        doc: &'a ReviewedDocument,
        pages: Vec<(&'a ReviewedPage, Vec<(usize, usize, String)>)>,
    }
    let mut usable: Vec<Usable> = Vec::new();
    for d in docs {
        let all: Vec<&Decision> = d.pages.iter().flat_map(|p| p.decisions.iter()).collect();
        if all.iter().any(|x| x.status == Status::Pending) {
            stats.documents_pending += 1;
            continue;
        }
        if all.is_empty() {
            stats.documents_unreviewed += 1;
            continue;
        }
        let mut pages = Vec::new();
        for p in &d.pages {
            if p.text.trim().is_empty() {
                continue;
            }
            match place_approved(p) {
                Some(spans) => pages.push((p, spans)),
                None => stats.pages_dropped_unplaceable += 1,
            }
        }
        if pages.is_empty() {
            continue;
        }
        stats.approved += all.iter().filter(|x| x.status == Status::Approved).count();
        stats.rejected += all.iter().filter(|x| x.status == Status::Rejected).count();
        usable.push(Usable { doc: d, pages });
    }
    stats.documents_used = usable.len();

    // 2. split by file group, deterministic
    let mut groups: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (i, u) in usable.iter().enumerate() {
        let key = if u.doc.file_hash.is_empty() { u.doc.id.clone() } else { u.doc.file_hash.clone() };
        groups.entry(key).or_default().push(i);
    }
    let mut order: Vec<(&String, &Vec<usize>)> = groups.iter().collect();
    order.sort_by_key(|(k, _)| sha_u64(k));
    let n_val = if order.len() < 2 {
        0
    } else {
        ((order.len() as f64 * VALIDATION_SHARE).ceil() as usize).max(MIN_VALIDATION_DOCUMENTS).min(order.len() - 1)
    };
    let val_idx: BTreeSet<usize> = order.iter().take(n_val).flat_map(|(_, v)| v.iter().copied()).collect();

    // 3. chunks → examples; validation pages → eval pages
    let mut train = Vec::new();
    let mut validation = Vec::new();
    let mut validation_pages = Vec::new();
    let mut train_documents = BTreeSet::new();
    let mut validation_documents = BTreeSet::new();
    for (i, u) in usable.iter().enumerate() {
        let is_val = val_idx.contains(&i);
        if is_val {
            validation_documents.insert(u.doc.id.clone());
        } else {
            train_documents.insert(u.doc.id.clone());
        }
        for (p, spans) in &u.pages {
            if is_val {
                stats.validation_labels += spans.len();
                validation_pages.push(EvalPage {
                    document: u.doc.id.clone(),
                    page: p.page,
                    text: p.text.clone(),
                    labels: spans.iter().map(|(s, e, c)| Label { start: *s, end: *e, category: c.clone(), optional: false }).collect(),
                });
            } else {
                for (_, _, c) in spans {
                    *stats.by_category.entry(c.clone()).or_default() += 1;
                }
            }
            let words = llm_scanner::tokenize_words(&p.text);
            if words.is_empty() {
                continue;
            }
            for chunk in llm_scanner::chunk_words(&words) {
                let (cs, ce) = (chunk[0].start, chunk[chunk.len() - 1].end);
                let mut items: Vec<(String, String)> = Vec::new();
                let mut seen: BTreeSet<(String, String)> = BTreeSet::new();
                for (s, e, c) in spans {
                    if *s >= cs && *e <= ce {
                        let t = p.text[*s..*e].to_string();
                        if seen.insert((t.clone(), c.clone())) {
                            items.push((t, c.clone()));
                        }
                    }
                }
                items.truncate(MAX_ITEMS);
                let chunk_text = p.text[cs..ce].to_string();
                let mut ex = Example { document: u.doc.id.clone(), chunk_text, items, est_tokens: 0 };
                ex.est_tokens = estimate_tokens(&ex.chunk_text, &ex.answer());
                if ex.est_tokens > MAX_CONTEXT {
                    stats.too_long_dropped += 1;
                    continue;
                }
                if is_val { validation.push(ex) } else { train.push(ex) }
            }
        }
    }

    // 4. leakage guard: identical chunk text on both sides
    let val_texts: HashMap<String, ()> = validation.iter().map(|e| (normalized(&e.chunk_text), ())).collect();
    let before = train.len();
    train.retain(|e| !val_texts.contains_key(&normalized(&e.chunk_text)));
    stats.duplicates_dropped = before - train.len();

    stats.train_documents = train_documents.len();
    stats.validation_documents = validation_documents.len();
    stats.train_examples = train.len();
    stats.train_positive = train.iter().filter(|e| !e.items.is_empty()).count();
    stats.validation_examples = validation.len();
    let max_tokens = train.iter().chain(validation.iter()).map(|e| e.est_tokens).max().unwrap_or(0);
    stats.context_length = context_length_for(max_tokens);
    Dataset { train, validation, validation_pages, train_documents, validation_documents, stats }
}

/// Tokens added on top of the measured counts: the assistant turn's chat
/// markup (Qwen3 adds an empty think block) and rounding.
pub const MEASURED_MARGIN: usize = 32;

impl Dataset {
    /// Replace the estimates with token counts measured with the model's
    /// own tokenizer (`counts[i]` for `train` then `validation`, in order),
    /// size the context to the longest conversation (+ margin, rounded up
    /// to a multiple of 128), and drop conversations above [`MAX_CONTEXT`]. QVAC pads
    /// every conversation to the context length, so a tight context is
    /// what keeps training time down.
    pub fn apply_token_counts(&mut self, counts: &[usize]) {
        assert_eq!(counts.len(), self.train.len() + self.validation.len());
        let (tc, vc) = counts.split_at(self.train.len());
        for (e, c) in self.train.iter_mut().zip(tc).chain(self.validation.iter_mut().zip(vc)) {
            e.est_tokens = c + MEASURED_MARGIN;
        }
        let before = self.train.len() + self.validation.len();
        self.train.retain(|e| e.est_tokens <= MAX_CONTEXT);
        self.validation.retain(|e| e.est_tokens <= MAX_CONTEXT);
        self.stats.too_long_dropped += before - self.train.len() - self.validation.len();
        self.stats.train_examples = self.train.len();
        self.stats.train_positive = self.train.iter().filter(|e| !e.items.is_empty()).count();
        self.stats.validation_examples = self.validation.len();
        let max = self.train.iter().chain(self.validation.iter()).map(|e| e.est_tokens).max().unwrap_or(0);
        // A multiple of the 128-token training batch: QVAC aborts otherwise
        // (GGML_ASSERT n_ctx % n_batch == 0).
        self.stats.context_length = (max.div_ceil(128) * 128).clamp(256, MAX_CONTEXT);
    }
}

/// Training context: the longest estimated conversation plus a margin,
/// rounded up to 128, within [512, MAX_CONTEXT].
pub fn context_length_for(max_tokens: usize) -> usize {
    let with_margin = max_tokens + max_tokens / 8;
    (with_margin.div_ceil(128) * 128).clamp(512, MAX_CONTEXT)
}

/// Write examples as JSONL (0600 on Unix).
pub fn write_jsonl(path: &Path, examples: &[Example]) -> std::io::Result<()> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(path)?;
    for e in examples {
        f.write_all(e.to_jsonl().as_bytes())?;
        f.write_all(b"\n")?;
    }
    f.sync_all()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn dec(text: &str, page: &str, category: &str, status: Status) -> Decision {
        let start = page.find(text).unwrap_or(0);
        Decision { start, end: start + text.len(), text: text.into(), category: category.into(), status }
    }

    /// A synthetic reviewed document with one page about `name`.
    pub(crate) fn doc(id: &str, hash: &str, name: &str, status: Status) -> ReviewedDocument {
        let text = format!(
            "SERVICES AGREEMENT. The Client, {}, residing at 12 Oak Lane, agrees with Acme Holdings LLC. The Effective Date is set out above. Signed in Springfield.",
            name
        );
        let decisions = vec![
            dec(name, &text, "PersonName", Status::Approved),
            dec("Acme Holdings LLC", &text, "CompanyName", status),
            dec("Effective Date", &text, "PersonName", Status::Rejected),
        ];
        ReviewedDocument { id: id.into(), file_hash: hash.into(), pages: vec![ReviewedPage { page: 0, text, decisions }] }
    }

    #[test]
    fn eligibility_answers_and_rejections() {
        let docs = vec![
            doc("d1", "h1", "Maria Santos", Status::Approved),
            doc("d2", "h2", "John Smith", Status::Pending),
            ReviewedDocument { id: "d3".into(), file_hash: "h3".into(), pages: vec![ReviewedPage { page: 0, text: "Nothing here.".into(), decisions: vec![] }] },
        ];
        let ds = build(&docs);
        assert_eq!(ds.stats.documents_used, 1);
        assert_eq!(ds.stats.documents_pending, 1);
        assert_eq!(ds.stats.documents_unreviewed, 1);
        assert_eq!(ds.stats.approved, 2);
        assert_eq!(ds.stats.rejected, 1);
        let all: Vec<&Example> = ds.train.iter().chain(ds.validation.iter()).collect();
        assert_eq!(all.len(), 1);
        let ans: serde_json::Value = serde_json::from_str(&all[0].answer()).unwrap();
        let items = ans["entities"].as_array().unwrap();
        assert_eq!(items.len(), 2);
        // keys come out in the order the constrained decoder emits them
        let first = if item_keys()[0] == "category" {
            r#"{"entities":[{"category":"PersonName","text":"Maria Santos"}"#
        } else {
            r#"{"entities":[{"text":"Maria Santos","category":"PersonName"}"#
        };
        assert!(all[0].answer().starts_with(first), "{}", all[0].answer());
        // the rejected detection is not part of the answer
        assert!(!all[0].answer().contains("Effective Date"));
        // SFT line: system, user, assistant
        let line: serde_json::Value = serde_json::from_str(&all[0].to_jsonl()).unwrap();
        let roles: Vec<&str> = line["messages"].as_array().unwrap().iter().map(|m| m["role"].as_str().unwrap()).collect();
        assert_eq!(roles, ["system", "user", "assistant"]);
        assert!(line["messages"][1]["content"].as_str().unwrap().starts_with("Document:\n"));
    }

    #[test]
    fn split_is_by_document_deterministic_and_leak_free() {
        let names = ["Ana Ribeiro", "John Mallory", "Carla Nunes", "Peter Vance", "Lucia Ferraz", "Tom Becker", "Rita Gomes", "Owen Pratt", "Ines Duarte", "Hugo Lima"];
        let mut docs: Vec<ReviewedDocument> =
            names.iter().enumerate().map(|(i, n)| doc(&format!("d{}", i), &format!("h{}", i), n, Status::Approved)).collect();
        // The same file uploaded twice (same hash): must land on one side.
        docs.push(doc("d0-copy", "h0", "Ana Ribeiro", Status::Approved));
        // Different file, identical text to d3: the training copy is dropped.
        docs.push(doc("d3-twin", "h-other", "Peter Vance", Status::Approved));
        let a = build(&docs);
        let b = build(&docs);
        assert_eq!(a.validation_documents, b.validation_documents, "deterministic");
        assert!(a.train_documents.is_disjoint(&a.validation_documents));
        assert!(a.stats.validation_documents >= MIN_VALIDATION_DOCUMENTS);
        let side = |id: &str| a.validation_documents.contains(id);
        assert_eq!(side("d0"), side("d0-copy"), "copies of one file stay together");
        let val_texts: BTreeSet<String> = a.validation.iter().map(|e| normalized(&e.chunk_text)).collect();
        assert!(a.train.iter().all(|e| !val_texts.contains(&normalized(&e.chunk_text))), "no chunk text on both sides");
        if side("d3") != side("d3-twin") {
            assert!(a.stats.duplicates_dropped >= 1);
        }
        // validation pages carry the approved spans as labels
        let labels: usize = a.validation_pages.iter().map(|p| p.labels.len()).sum();
        assert_eq!(labels, a.stats.validation_labels);
        assert!(a.validation_pages.iter().all(|p| p.labels.iter().all(|l| &p.text[l.start..l.end] != "Effective Date")));
    }

    #[test]
    fn minimums_and_placement() {
        let small = build(&[doc("d1", "h1", "Maria Santos", Status::Approved), doc("d2", "h2", "John Smith", Status::Approved)]);
        assert!(!small.ready());
        let codes: Vec<&str> = small.shortfalls().iter().map(|s| s.code).collect();
        assert!(codes.contains(&"documents") && codes.contains(&"trainExamples"), "{:?}", codes);
        // offsets that do not match the text: placed by searching the string
        let mut d = doc("d1", "h1", "Maria Santos", Status::Approved);
        d.pages[0].decisions[0].start = 0;
        d.pages[0].decisions[0].end = 3;
        let ds = build(&[d.clone()]);
        assert_eq!(ds.stats.pages_dropped_unplaceable, 0);
        assert!(ds.train.iter().chain(ds.validation.iter()).any(|e| e.items.iter().any(|(t, _)| t == "Maria Santos")));
        // an approved string that is not on the page: the page is not used
        d.pages[0].decisions[0].text = "Somebody Else".into();
        let ds = build(&[d]);
        assert_eq!(ds.stats.pages_dropped_unplaceable, 1);
        assert_eq!(ds.stats.documents_used, 0);
    }

    #[test]
    fn context_length_and_long_chunks() {
        assert_eq!(context_length_for(100), 512);
        assert_eq!(context_length_for(900), 1024);
        assert_eq!(context_length_for(5000), MAX_CONTEXT);
        let short = estimate_tokens("Maria Santos", "{}");
        assert!(short > 400 && short < 1500, "system prompt dominates: {}", short);
        // 150-word chunks of long legal words still fit under the cap
        let long_words = vec!["Arrendamiento"; 150].join(" ");
        assert!(estimate_tokens(&long_words, "{\"entities\":[]}") <= MAX_CONTEXT);
    }

    #[test]
    fn measured_token_counts_size_the_context() {
        let names = ["Ana Ribeiro", "John Mallory", "Carla Nunes", "Peter Vance", "Lucia Ferraz", "Tom Becker"];
        let docs: Vec<ReviewedDocument> =
            names.iter().enumerate().map(|(i, n)| doc(&format!("d{}", i), &format!("h{}", i), n, Status::Approved)).collect();
        let mut ds = build(&docs);
        let n = ds.train.len() + ds.validation.len();
        let mut counts = vec![700; n];
        counts[0] = 3000; // one conversation too long for the cap
        ds.apply_token_counts(&counts);
        assert_eq!(ds.stats.too_long_dropped, 1);
        assert_eq!(ds.train.len() + ds.validation.len(), n - 1);
        assert_eq!(ds.stats.context_length, 768, "700 + 32 rounded up to a multiple of 128");
    }

    #[test]
    fn jsonl_written_private() {
        let dir = std::env::temp_dir().join(format!("qvault-ds-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let ds = build(&[doc("d1", "h1", "Maria Santos", Status::Approved)]);
        let p = dir.join("train.jsonl");
        let all: Vec<Example> = ds.train.iter().chain(ds.validation.iter()).cloned().collect();
        write_jsonl(&p, &all).unwrap();
        let body = std::fs::read_to_string(&p).unwrap();
        assert_eq!(body.lines().count(), all.len());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o600);
        }
        let _ = std::fs::remove_dir_all(dir);
    }
}
