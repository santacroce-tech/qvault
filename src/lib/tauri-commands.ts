import { invoke } from "@tauri-apps/api/core";
import type {
  Document,
  Redaction,
  EntityRow,
  EntitySummary,
  DocumentPage,
  EntityGroup,
  EntityProposal,
  EntityGroupDocument,
  RegroupReport,
  RedactionNote,
} from "./types";

// Documents
export async function uploadDocument(filePath: string, pageCount: number): Promise<string> {
  return invoke("upload_document", { filePath, pageCount });
}

/** Upload a document from raw bytes (base64-encoded). Used as mobile fallback when native file dialog is unavailable. */
export async function uploadDocumentBytes(filename: string, data: string): Promise<string> {
  return invoke("upload_document_bytes", { filename, data });
}

export async function scanDocumentText(id: string, pages: string[]): Promise<number> {
  return invoke("scan_document_text", { id, pages });
}

export async function addManualRedaction(
  documentId: string,
  page: number,
  startOffset: number,
  endOffset: number,
  originalText: string,
  replacement: string,
  category: string
): Promise<string> {
  return invoke("add_manual_redaction", {
    documentId,
    page,
    startOffset,
    endOffset,
    originalText,
    replacement,
    category,
  });
}

export async function getDocument(id: string): Promise<Document> {
  return invoke("get_document", { id });
}

export async function getDocumentText(id: string, page: number): Promise<string> {
  return invoke("get_document_text", { id, page });
}

export async function extractDocxText(id: string): Promise<string[]> {
  return invoke("extract_docx_text", { id });
}

export async function getDocumentBytes(id: string): Promise<string> {
  return invoke("get_document_bytes", { id });
}

export async function getDocumentEntities(documentId: string): Promise<EntityRow[]> {
  return invoke("get_document_entities", { documentId });
}

export async function getEntitySummary(): Promise<EntitySummary[]> {
  return invoke("get_entity_summary");
}

// Entity groups (Phase 4)

/** Bring groups up to date. `embed` also embeds new variants with the embedding model (if installed). */
export async function regroupEntities(embed = false): Promise<RegroupReport> {
  return invoke("regroup_entities", { embed });
}

export async function getEntityGroups(): Promise<EntityGroup[]> {
  return invoke("get_entity_groups");
}

export async function getEntityProposals(): Promise<EntityProposal[]> {
  return invoke("get_entity_proposals");
}

export async function getEntityGroupDocuments(groupId: string): Promise<EntityGroupDocument[]> {
  return invoke("get_entity_group_documents", { groupId });
}

/** Merge `others` into `target` (same category only). */
export async function mergeEntityGroups(target: string, others: string[]): Promise<void> {
  return invoke("merge_entity_groups", { target, others });
}

/** Take a variant out of its group; returns the new group id. */
export async function splitEntityVariant(variantId: string): Promise<string> {
  return invoke("split_entity_variant", { variantId });
}

/** "These are different": keep two groups apart. */
export async function dismissEntityProposal(groupA: string, groupB: string): Promise<void> {
  return invoke("dismiss_entity_proposal", { groupA, groupB });
}

/** Explanations of known-entity suggestions in a document. */
export async function getRedactionNotes(documentId: string): Promise<RedactionNote[]> {
  return invoke("get_redaction_notes", { documentId });
}

export async function getDocumentPages(documentId: string): Promise<DocumentPage[]> {
  return invoke("get_document_pages", { documentId });
}

export type RedactionModeType = "black_bar" | "text_replace";

/** Export a redacted DOCX. The backend reads the approved redactions itself. */
export async function exportRedactedDocx(
  id: string,
  redactionMode?: RedactionModeType,
): Promise<string> {
  return invoke("export_redacted_docx", { id, redactionMode });
}

/** A box to burn into a page image, in that image's pixels (origin top-left). */
export interface PixelRect {
  /** Approved redaction whose text this box covers. */
  redactionId: string;
  /** Which occurrence (0-based) of that text on the page; several boxes may share one. */
  occurrence: number;
  x: number;
  y: number;
  width: number;
  height: number;
}

/** A clean render of one page that carries approved redactions. */
export interface RedactedPageInput {
  /** 0-based page index */
  page: number;
  /** PNG, base64. Must be the plain page render: the backend burns the boxes. */
  imageBase64: string;
  rects: PixelRect[];
}

/**
 * Export a redacted PDF. Only pages in `pages` are rasterized; the backend
 * refuses (rejects with a message) if a redaction is missing a box or approved
 * text would remain anywhere in the output, including text still readable by
 * OCR on scanned pages. If a page that needs OCR was never scanned, it rejects
 * with `OCR_UNSCANNED:<0-based pages>|<message>` unless `acknowledgeUnscanned`.
 */
export async function exportRedactedPdf(
  id: string,
  pages: RedactedPageInput[],
  acknowledgeUnscanned = false,
): Promise<string> {
  return invoke("export_redacted_pdf", { id, pages, acknowledgeUnscanned });
}

// OCR (scanned pages and imported images)
export type OcrReason = "noText" | "littleText" | "mostlyImage";

export interface PageClass {
  /** 0-based */
  page: number;
  textChars: number;
  imageCoverage: number;
  needsOcr: boolean;
  reason: OcrReason | null;
}

export interface OcrStatus {
  available: boolean;
  code: "ok" | "unsupported" | "not_bundled" | "models_missing" | "engine_unavailable";
  reason: string | null;
  dpi: number;
}

/** A box on the page, in PDF points from the top-left of the displayed page. */
export interface OcrWordBox {
  x0: number;
  y0: number;
  x1: number;
  y1: number;
  line: number;
}

/** A run of the OCR page text mapped to one box (or none, for separators). */
export interface OcrSegment {
  text: string;
  boxIndex: number | null;
}

export interface OcrPageLayout {
  widthPt: number;
  heightPt: number;
  dpi: number;
  blocks: number;
  /** Normalised page text (= concatenation of segment texts). */
  text: string;
  boxes: OcrWordBox[];
  segments: OcrSegment[];
}

export type OcrPageStatus = "done" | "unavailable" | "cancelled" | "failed";

export interface OcrPageInfo {
  page: number;
  status: OcrPageStatus;
  reason: string | null;
  dpi: number | null;
  layout: OcrPageLayout | null;
}

export interface UnscannedPage {
  page: number;
  status: Exclude<OcrPageStatus, "done">;
  reason: string | null;
}

export async function classifyPdfPages(id: string, textChars: number[]): Promise<PageClass[]> {
  return invoke("classify_pdf_pages", { id, textChars });
}

export async function getOcrStatus(): Promise<OcrStatus> {
  return invoke("ocr_status");
}

/** OCR one page rendered at `dpi` (PNG base64). Errors start with OCR_CANCELLED / OCR_UNAVAILABLE / OCR_FAILED. */
export async function ocrPage(id: string, page: number, imageBase64: string, dpi: number): Promise<OcrPageLayout> {
  return invoke("ocr_page", { id, page, imageBase64, dpi });
}

export async function cancelOcr(id: string): Promise<boolean> {
  return invoke("ocr_cancel", { id });
}

export async function finishOcr(id: string, unscanned: UnscannedPage[]): Promise<void> {
  return invoke("ocr_finish", { id, unscanned });
}

export async function getOcrPages(id: string): Promise<OcrPageInfo[]> {
  return invoke("get_ocr_pages", { id });
}

export async function setOcrDpi(dpi: number): Promise<void> {
  return invoke("ai_set_ocr_dpi", { dpi });
}

export async function openFile(path: string): Promise<void> {
  return invoke("open_file", { path });
}

export async function deleteDocument(id: string): Promise<void> {
  return invoke("delete_document", { id });
}

// Redactions
export async function getRedactions(documentId: string): Promise<Redaction[]> {
  return invoke("get_redactions", { documentId });
}

export async function updateRedaction(
  id: string,
  status: string,
  replacement?: string
): Promise<void> {
  return invoke("update_redaction", { id, status, replacement });
}

export async function bulkApprove(
  documentId: string,
  category?: string
): Promise<void> {
  return invoke("bulk_approve", { documentId, category });
}

// AI engine (QVAC sidecar) + Model Manager
export type ModelPurpose = "ocr-detector" | "ocr-recognizer" | "llm" | "embedding";
export type FitVerdict = "likely-fits" | "likely-too-large" | "unknown";

export interface FitInfo {
  verdict: FitVerdict;
  evidence: string | null;
}

export interface DownloadState {
  received: number;
  total: number;
  active: boolean;
  error: string | null;
}

export interface ModelInfo {
  id: string;
  name: string;
  purpose: ModelPurpose;
  size: number;
  sha256: string;
  licence: string;
  source: string;
  downloadable: boolean;
  manualUrl: string | null;
  installed: boolean;
  custom: boolean;
  defaultLlm: boolean;
  download: DownloadState | null;
  fit: FitInfo | null;
  /** Approximate memory the model needs to run (bytes; 0 = unknown). */
  ramNeeded: number;
  /** Catalog note shown before download (licence or role caveats). */
  note: string | null;
}

export interface AiCapabilities {
  supported: boolean;
  sidecarBundled: boolean;
  sidecarRunning: boolean;
  sidecarAvailable: boolean;
  sidecarVersion: string | null;
  unavailableReason: string | null;
  ocrInstalled: boolean;
  /** OCR can run now (engine bundled and usable, models installed). */
  ocrAvailable: boolean;
  ocrDpi: number;
  layer3Enabled: boolean;
  layer3Model: string | null;
  layer3Ready: boolean;
  /** The entity-grouping embedding model is installed. */
  embeddingInstalled: boolean;
  /** User setting (default on). */
  entityEmbeddingsEnabled: boolean;
  /** Embeddings will be used for entity grouping. */
  embeddingReady: boolean;
  /** Phase 5: the trained detector adapter Layer 3 uses, if any. */
  activeAdapter: string | null;
  /** Why the active adapter was not used in the last scan (base model ran instead). */
  adapterNotice: string | null;
  models: ModelInfo[];
  /** Physical memory of this computer, when it can be read. */
  systemMemory: number | null;
}

export type ImportOutcome =
  | { status: "installed"; id: string }
  | { status: "needsConsent"; sha256: string; size: number; fileName: string }
  | { status: "installedCustom"; id: string };

export interface SelfTestReport {
  sidecar: string | null;
  error: string | null;
  ocrMs: number | null;
  ocrText: string | null;
  ocrError: string | null;
  layer3Model: string | null;
  layer3Ms: number | null;
  layer3Entities: string[];
  layer3Error: string | null;
  embeddingMs: number | null;
  embeddingDims: number | null;
  embeddingError: string | null;
}

/** `probe` starts the sidecar and computes fit verdicts for installed LLMs. */
export async function getAiCapabilities(probe = false): Promise<AiCapabilities> {
  return invoke("ai_capabilities", { probe });
}

export async function listModels(): Promise<ModelInfo[]> {
  return invoke("ai_list_models");
}

export async function downloadModel(id: string): Promise<void> {
  return invoke("ai_download_model", { id });
}

export async function cancelModelDownload(id: string): Promise<boolean> {
  return invoke("ai_cancel_download", { id });
}

export async function importModel(path: string, acceptUnknown = false): Promise<ImportOutcome> {
  return invoke("ai_import_model", { path, acceptUnknown });
}

/** Open an import-only model's pinned download link in the system browser. */
export async function openManualDownload(id: string): Promise<void> {
  return invoke("ai_open_manual_download", { id });
}

export async function deleteModel(id: string): Promise<void> {
  return invoke("ai_delete_model", { id });
}

export async function assessModelFit(id: string): Promise<FitInfo> {
  return invoke("ai_assess_fit", { id });
}

export async function setLayer3(enabled: boolean, modelId?: string): Promise<void> {
  return invoke("ai_set_layer3", { enabled, modelId: modelId ?? null });
}

export async function setEntityEmbeddings(enabled: boolean): Promise<void> {
  return invoke("ai_set_entity_embeddings", { enabled });
}

export async function runAiSelfTest(): Promise<SelfTestReport> {
  return invoke("ai_self_test");
}

// Detector training (Phase 5): opt-in LoRA fine-tuning on the user's own
// review decisions.

export interface Prf {
  precision: number;
  recall: number;
  f1: number;
}

export interface EvalMetrics {
  /** Layers 1+2+3 (what the reviewer sees). */
  combined: Prf;
  layer3: Prf;
  coveredRecall: number;
}

export interface Comparison {
  pages: number;
  labels: number;
  base: EvalMetrics;
  adapter: EvalMetrics;
  secondsBase: number;
  secondsAdapter: number;
}

export interface AdapterEvaluation {
  evaluatedAt: string;
  validation: Comparison | null;
  synthetic: Comparison | null;
  passed: boolean;
  syntheticWarning: boolean;
  reasons: string[];
}

export interface AdapterTraining {
  epochs: number;
  learningRate: number;
  loraRank: number;
  loraAlpha: number;
  contextLength: number;
  trainDocuments: number;
  validationDocuments: number;
  trainExamples: number;
  validationExamples: number;
  durationMs: number;
  trainLoss: number | null;
  validationLoss: number | null;
}

export interface AdapterInfo {
  id: string;
  name: string;
  createdAt: string;
  baseModelId: string;
  baseModelName: string;
  baseModelSha256: string;
  adapterSha256: string;
  adapterSize: number;
  origin: "trained" | "imported";
  importedAt: string | null;
  training: AdapterTraining | null;
  evaluation: AdapterEvaluation | null;
  reportedEvaluation: AdapterEvaluation | null;
  active: boolean;
  activatable: boolean;
  baseInstalled: boolean;
}

export interface FinetuneJob {
  active: boolean;
  runId: string;
  kind: "train" | "evaluate" | "";
  stage: "dataset" | "loading" | "training" | "evaluating" | "done" | "failed" | "cancelled" | "";
  evalSet: "validation" | "synthetic" | null;
  evalModel: "base" | "adapter" | null;
  step: number;
  totalSteps: number;
  epoch: number;
  loss: number | null;
  etaMs: number | null;
  page: number;
  pages: number;
  elapsedMs: number;
  adapterId: string | null;
  outcome: "activated" | "warning" | "rejected" | "kept" | null;
  evaluation: AdapterEvaluation | null;
  error: string | null;
}

export interface FinetuneRun {
  id: string;
  kind: string;
  startedAt: string;
  finishedAt: string | null;
  baseModel: string;
  adapterId: string | null;
  status: string;
  outcome: string | null;
}

export interface FinetuneStatus {
  optedIn: boolean;
  job: FinetuneJob;
  baseModel: string | null;
  baseModelName: string | null;
  baseUntrainable: string | null;
  activeAdapter: string | null;
  adapterNotice: string | null;
  adapters: AdapterInfo[];
  runs: FinetuneRun[];
  minimums: {
    documents: number;
    validationDocuments: number;
    trainExamples: number;
    trainPositive: number;
    validationLabels: number;
  };
  systemMemory: number | null;
}

export interface DatasetStats {
  documentsTotal: number;
  documentsUsed: number;
  documentsPending: number;
  documentsUnreviewed: number;
  pagesDroppedUnplaceable: number;
  approved: number;
  rejected: number;
  trainDocuments: number;
  validationDocuments: number;
  trainExamples: number;
  trainPositive: number;
  validationExamples: number;
  validationLabels: number;
  duplicatesDropped: number;
  tooLongDropped: number;
  byCategory: Record<string, number>;
  contextLength: number;
}

export interface DatasetPreview {
  stats: DatasetStats;
  shortfalls: { code: string; have: number; need: number }[];
  ready: boolean;
  samples: { excerpt: string; items: { text: string; category: string }[] }[];
}

export interface AdapterImportPreview {
  name: string;
  createdAt: string;
  origin: string;
  baseModelId: string;
  baseModelName: string;
  adapterSha256: string;
  adapterSize: number;
  appVersion: string;
  training: AdapterTraining | null;
  reportedEvaluation: AdapterEvaluation | null;
}

export async function getFinetuneStatus(): Promise<FinetuneStatus> {
  return invoke("ft_status");
}

export async function setFinetuneOptIn(enabled: boolean): Promise<void> {
  return invoke("ft_set_opt_in", { enabled });
}

export async function previewTrainingData(): Promise<DatasetPreview> {
  return invoke("ft_preview_dataset");
}

/** Starts in the background; progress arrives as `finetune-progress` events. */
export async function startTraining(epochs?: number): Promise<void> {
  return invoke("ft_start_training", { epochs: epochs ?? null });
}

export async function cancelTraining(): Promise<boolean> {
  return invoke("ft_cancel");
}

export async function evaluateAdapter(id: string): Promise<void> {
  return invoke("ft_evaluate_adapter", { id });
}

export async function activateAdapter(id: string, confirmWarning = false): Promise<void> {
  return invoke("ft_activate_adapter", { id, confirmWarning });
}

/** One-click rollback to the base model. */
export async function deactivateAdapter(): Promise<void> {
  return invoke("ft_deactivate_adapter");
}

export async function deleteAdapter(id: string): Promise<void> {
  return invoke("ft_delete_adapter", { id });
}

export async function exportAdapter(id: string, path: string): Promise<number> {
  return invoke("ft_export_adapter", { id, path });
}

export async function inspectAdapterPackage(path: string): Promise<AdapterImportPreview> {
  return invoke("ft_inspect_adapter", { path });
}

export async function importAdapterPackage(path: string): Promise<Omit<AdapterInfo, "active" | "activatable" | "baseInstalled">> {
  return invoke("ft_import_adapter", { path });
}

// History
export async function getHistory(
  offset: number,
  limit: number
): Promise<Document[]> {
  return invoke("get_history", { offset, limit });
}

export async function searchHistory(query: string): Promise<Document[]> {
  return invoke("search_history", { query });
}
