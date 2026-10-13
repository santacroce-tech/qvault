import { useCallback, useEffect, useState } from "react";
import { useTranslation } from "react-i18next";
import { open, save, ask } from "@tauri-apps/plugin-dialog";
import {
  getFinetuneStatus,
  setFinetuneOptIn,
  previewTrainingData,
  startTraining,
  cancelTraining,
  evaluateAdapter,
  activateAdapter,
  deactivateAdapter,
  deleteAdapter,
  exportAdapter,
  inspectAdapterPackage,
  importAdapterPackage,
  type AdapterInfo,
  type AdapterEvaluation,
  type Comparison,
  type DatasetPreview,
  type FinetuneJob,
  type FinetuneStatus,
} from "../lib/tauri-commands";

// Measured training time (2 passes, 36 passages from 12 documents) and peak
// memory on an Apple M4 Pro with Metal; docs/qvac-integration.md §13.4.
const MEASURED = { small: "14 min", large: "36 min", memSmall: "1.9 GB", memLarge: "3.1 GB" };

const pct = (x: number) => `${(100 * x).toFixed(1)}`;

function formatBytes(n: number): string {
  if (n >= 1024 ** 3) return `${(n / 1024 ** 3).toFixed(2)} GB`;
  if (n >= 1024 ** 2) return `${Math.round(n / 1024 ** 2)} MB`;
  return `${Math.max(1, Math.round(n / 1024))} KB`;
}

function formatDuration(ms: number): string {
  const s = Math.round(ms / 1000);
  if (s < 90) return `${s} s`;
  return `${Math.round(s / 60)} min`;
}

function ComparisonTable({ title, c }: { title: string; c: Comparison }) {
  const { t } = useTranslation();
  const row = (label: string, b: number, a: number) => (
    <tr>
      <td className="pr-3 text-gray-500">{label}</td>
      <td className="pr-3 text-right tabular-nums">{pct(b)}</td>
      <td className={`text-right tabular-nums ${a > b ? "text-green-700" : a < b ? "text-red-600" : ""}`}>{pct(a)}</td>
    </tr>
  );
  return (
    <div>
      <div className="text-xs font-medium text-gray-700">
        {title} · {t("training.pagesLabels", { pages: c.pages, labels: c.labels })}
      </div>
      <table className="text-xs mt-1">
        <thead>
          <tr className="text-gray-400">
            <th className="pr-3 text-left font-normal" />
            <th className="pr-3 text-right font-normal">{t("training.base")}</th>
            <th className="text-right font-normal">{t("training.adapter")}</th>
          </tr>
        </thead>
        <tbody>
          {row(t("training.f1"), c.base.combined.f1, c.adapter.combined.f1)}
          {row(t("training.recall"), c.base.combined.recall, c.adapter.combined.recall)}
          {row(t("training.precision"), c.base.combined.precision, c.adapter.combined.precision)}
          {row(t("training.layer3F1"), c.base.layer3.f1, c.adapter.layer3.f1)}
        </tbody>
      </table>
    </div>
  );
}

function EvaluationView({ ev, reported = false }: { ev: AdapterEvaluation; reported?: boolean }) {
  const { t } = useTranslation();
  return (
    <div className="space-y-2">
      {reported && <p className="text-xs text-amber-700">{t("training.reportedNote")}</p>}
      <div className="flex flex-wrap gap-6">
        {ev.validation && <ComparisonTable title={t("training.onYourDocuments")} c={ev.validation} />}
        {ev.synthetic && <ComparisonTable title={t("training.onTestSet")} c={ev.synthetic} />}
      </div>
      {!reported && (
        <p className={`text-xs ${ev.passed ? "text-green-700" : "text-red-600"}`}>
          {ev.passed
            ? t("training.rulePassed")
            : t("training.ruleFailed", { reasons: ev.reasons.map((r) => t(`training.reason.${r}`)).join("; ") })}
        </p>
      )}
      {!reported && ev.syntheticWarning && <p className="text-xs text-amber-700">{t("training.syntheticWarning")}</p>}
    </div>
  );
}

function JobProgress({ job, onCancel }: { job: FinetuneJob; onCancel: () => void }) {
  const { t } = useTranslation();
  let label = t(`training.stage.${job.stage || "dataset"}`);
  let frac = 0;
  if (job.stage === "training" && job.totalSteps > 0) {
    frac = Math.min(1, job.page / job.totalSteps);
    label = t("training.trainingProgress", { epoch: job.epoch + 1, loss: job.loss != null ? job.loss.toFixed(3) : "–" });
  } else if (job.stage === "evaluating" && job.pages > 0) {
    frac = job.page / job.pages;
    label = t("training.evaluatingProgress", {
      set: t(`training.set.${job.evalSet ?? "synthetic"}`),
      model: t(`training.${job.evalModel ?? "base"}`),
      page: job.page,
      pages: job.pages,
    });
  }
  return (
    <div className="rounded-lg bg-blue-50 p-3 space-y-2" role="status">
      <div className="text-sm text-blue-800">{label}</div>
      <div className="w-full bg-blue-100 rounded-full h-1.5">
        <div className="bg-blue-500 h-1.5 rounded-full transition-all duration-300" style={{ width: `${(frac * 100).toFixed(1)}%` }} />
      </div>
      <div className="flex items-center justify-between text-[11px] text-blue-700">
        <span>{job.etaMs && job.stage === "training" ? t("training.eta", { time: formatDuration(job.etaMs) }) : ""}</span>
        <button onClick={onCancel} className="px-3 py-1 text-xs rounded-lg bg-white text-blue-700 hover:bg-blue-100">
          {t("training.cancel")}
        </button>
      </div>
      <p className="text-[11px] text-blue-700">{t("training.layer3Paused")}</p>
    </div>
  );
}

export default function DetectorTraining() {
  const { t } = useTranslation();
  const [status, setStatus] = useState<FinetuneStatus | null>(null);
  const [preview, setPreview] = useState<DatasetPreview | null>(null);
  const [busy, setBusy] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [notice, setNotice] = useState<string | null>(null);
  const [job, setJob] = useState<FinetuneJob | null>(null);

  const refresh = useCallback(async () => {
    try {
      const s = await getFinetuneStatus();
      setStatus(s);
      setJob(s.job.runId ? s.job : null);
    } catch (e) {
      console.warn("[Qvault] training status unavailable:", e);
    }
  }, []);

  useEffect(() => {
    refresh();
  }, [refresh]);

  useEffect(() => {
    let unlisten: (() => void) | null = null;
    let cancelled = false;
    (async () => {
      try {
        const { listen } = await import("@tauri-apps/api/event");
        const u = await listen<FinetuneJob>("finetune-progress", (e) => {
          setJob(e.payload);
          if (!e.payload.active) refresh();
        });
        if (cancelled) u();
        else unlisten = u;
      } catch {
        // browser preview
      }
    })();
    return () => {
      cancelled = true;
      unlisten?.();
    };
  }, [refresh]);

  const run = async (key: string, fn: () => Promise<void>) => {
    setBusy(key);
    setError(null);
    setNotice(null);
    try {
      await fn();
    } catch (e) {
      setError(String(e));
    } finally {
      setBusy(null);
      refresh();
    }
  };

  if (!status) return <p className="text-sm text-gray-500">{t("ai.loading")}</p>;

  const running = !!job?.active;
  const canTrain = status.optedIn && !running && !status.baseUntrainable && !!preview?.ready;

  const handleOptIn = (enabled: boolean) =>
    run("optin", async () => {
      if (enabled) {
        const ok = await ask(t("training.optInConfirm"), { title: t("training.optInTitle"), kind: "info" });
        if (!ok) return;
      }
      await setFinetuneOptIn(enabled);
      setPreview(null);
    });

  const handlePreview = () => run("preview", async () => setPreview(await previewTrainingData()));

  const handleTrain = () =>
    run("train", async () => {
      const ok = await ask(
        t("training.trainConfirm", { model: status.baseModelName ?? status.baseModel ?? "", examples: preview?.stats.trainExamples ?? 0 }),
        { title: t("training.trainTitle"), kind: "info" }
      );
      if (!ok) return;
      await startTraining();
    });

  const handleActivate = (a: AdapterInfo) =>
    run(`act-${a.id}`, async () => {
      let confirm = false;
      if (a.evaluation?.syntheticWarning) {
        confirm = await ask(t("training.activateWarningConfirm"), { title: t("training.activateTitle"), kind: "warning" });
        if (!confirm) return;
      } else if (a.origin === "imported") {
        const ok = await ask(t("training.activateImportedConfirm", { name: a.name }), { title: t("training.activateTitle"), kind: "info" });
        if (!ok) return;
      }
      await activateAdapter(a.id, confirm);
      setNotice(t("training.activated"));
    });

  const handleRollback = () =>
    run("rollback", async () => {
      await deactivateAdapter();
      setNotice(t("training.rolledBack"));
    });

  const handleDelete = (a: AdapterInfo) =>
    run(`del-${a.id}`, async () => {
      const ok = await ask(t("training.deleteConfirm", { name: a.name }), { title: t("training.deleteTitle"), kind: "warning" });
      if (!ok) return;
      await deleteAdapter(a.id);
    });

  const handleExport = (a: AdapterInfo) =>
    run(`exp-${a.id}`, async () => {
      const ok = await ask(t("training.exportConfirm"), { title: t("training.exportTitle"), kind: "warning" });
      if (!ok) return;
      const path = await save({ defaultPath: "qvault-detector.qvadapter", filters: [{ name: "Qvault adapter", extensions: ["qvadapter"] }] });
      if (!path) return;
      const size = await exportAdapter(a.id, path);
      setNotice(t("training.exported", { size: formatBytes(size) }));
    });

  const handleImport = () =>
    run("import", async () => {
      const selected = await open({ multiple: false, filters: [{ name: "Qvault adapter", extensions: ["qvadapter"] }] });
      if (!selected || Array.isArray(selected)) return;
      const p = await inspectAdapterPackage(selected);
      const lines = [
        t("training.importWhat", { name: p.name, base: p.baseModelName, created: p.createdAt.slice(0, 10), size: formatBytes(p.adapterSize) }),
        `SHA-256 ${p.adapterSha256.slice(0, 16)}…`,
      ];
      if (p.training) lines.push(t("training.importTrainedOn", { count: p.training.trainDocuments }));
      const rv = p.reportedEvaluation?.validation ?? p.reportedEvaluation?.synthetic;
      if (rv) lines.push(t("training.importReported", { base: pct(rv.base.combined.f1), adapter: pct(rv.adapter.combined.f1) }));
      lines.push(t("training.importNotActive"));
      const ok = await ask(lines.join("\n\n"), { title: t("training.importTitle"), kind: "info" });
      if (!ok) return;
      await importAdapterPackage(selected);
      setNotice(t("training.imported"));
    });

  const handleEvaluate = (a: AdapterInfo) => run(`eval-${a.id}`, async () => { await evaluateAdapter(a.id); });

  const handleCancel = () => run("cancel", async () => { await cancelTraining(); });

  const stats = preview?.stats;
  const topCategories = stats
    ? Object.entries(stats.byCategory).sort((a, b) => b[1] - a[1]).slice(0, 6)
    : [];
  const finished = job && !job.active && job.stage ? job : null;

  return (
    <div className="space-y-4">
      <p className="text-sm text-gray-600">{t("training.description")}</p>
      <div className="text-xs text-gray-600 bg-gray-50 rounded-lg p-3 space-y-1">
        <div className="font-medium text-gray-700">{t("training.dataTitle")}</div>
        <ul className="list-disc pl-4 space-y-1">
          <li>{t("training.dataWhat")}</li>
          <li>{t("training.dataWhere")}</li>
          <li>{t("training.dataAdapter")}</li>
          <li>{t("training.dataReview")}</li>
        </ul>
      </div>

      <label className="flex items-center gap-3 cursor-pointer">
        <input
          type="checkbox"
          checked={status.optedIn}
          disabled={busy !== null}
          onChange={(e) => handleOptIn(e.target.checked)}
          className="w-4 h-4 text-blue-600 rounded focus:ring-blue-500"
        />
        <span className="text-sm text-gray-700">{t("training.optIn")}</span>
      </label>

      {status.optedIn && (
        <div className="space-y-3">
          <p className="text-xs text-gray-600">
            {status.baseUntrainable
              ? t("training.baseUntrainable", { reason: status.baseUntrainable })
              : t("training.baseModel", { model: status.baseModelName ?? status.baseModel ?? "" })}
          </p>
          <p className="text-xs text-gray-500">{t("training.hardware", MEASURED)}</p>

          <div className="flex flex-wrap gap-2">
            <button
              onClick={handlePreview}
              disabled={busy !== null || running}
              className="px-4 py-2 bg-gray-100 text-gray-700 text-sm rounded-lg hover:bg-gray-200 disabled:opacity-50"
            >
              {busy === "preview" ? t("training.previewing") : t("training.preview")}
            </button>
            <button
              onClick={handleTrain}
              disabled={busy !== null || !canTrain}
              title={!preview ? t("training.previewFirst") : undefined}
              className="px-4 py-2 bg-blue-600 text-white text-sm rounded-lg hover:bg-blue-700 disabled:opacity-50"
            >
              {t("training.train")}
            </button>
          </div>

          {stats && (
            <div className="text-xs text-gray-600 bg-gray-50 rounded-lg p-3 space-y-2">
              <div>
                {t("training.statsDocuments", { count: stats.documentsUsed })}{" "}
                {t("training.statsSplit", { train: stats.trainDocuments, validation: stats.validationDocuments })}
              </div>
              <div>
                {t("training.statsExamples", { count: stats.trainExamples })} ·{" "}
                {t("training.statsValidation", { count: stats.validationExamples, labels: stats.validationLabels })}
              </div>
              <div>{t("training.statsDecisions", { approved: stats.approved, rejected: stats.rejected })}</div>
              {stats.documentsPending > 0 && <div className="text-amber-700">{t("training.statsPending", { count: stats.documentsPending })}</div>}
              {stats.pagesDroppedUnplaceable > 0 && <div>{t("training.statsUnplaceable", { count: stats.pagesDroppedUnplaceable })}</div>}
              {stats.duplicatesDropped > 0 && <div>{t("training.statsDuplicates", { count: stats.duplicatesDropped })}</div>}
              {topCategories.length > 0 && (
                <div className="flex flex-wrap gap-1">
                  {topCategories.map(([c, n]) => (
                    <span key={c} className="bg-white border border-gray-200 rounded px-1.5 py-0.5">
                      {t(`pii.${c}`, { defaultValue: c })} · {n}
                    </span>
                  ))}
                </div>
              )}
              {preview && !preview.ready && (
                <ul className="text-amber-700 list-disc pl-4">
                  {preview.shortfalls.map((s) => (
                    <li key={s.code}>{t(`training.shortfall.${s.code}`, { have: s.have, need: s.need })}</li>
                  ))}
                </ul>
              )}
              {preview && preview.samples.length > 0 && (
                <div className="space-y-2 pt-1">
                  <div className="font-medium text-gray-700">{t("training.samplesTitle")}</div>
                  {preview.samples.map((s, i) => (
                    <div key={i} className="bg-white border border-gray-200 rounded p-2">
                      <div className="text-gray-700">{s.excerpt}</div>
                      <div className="mt-1 flex flex-wrap gap-1">
                        {s.items.length === 0 ? (
                          <span className="text-gray-400">{t("training.sampleNothing")}</span>
                        ) : (
                          s.items.map((it, k) => (
                            <span key={k} className="bg-amber-50 text-amber-800 rounded px-1.5 py-0.5">
                              {it.text} · {t(`pii.${it.category}`, { defaultValue: it.category })}
                            </span>
                          ))
                        )}
                      </div>
                    </div>
                  ))}
                  <p className="text-gray-400">{t("training.samplesLocal")}</p>
                </div>
              )}
            </div>
          )}
        </div>
      )}

      {running && job && <JobProgress job={job} onCancel={handleCancel} />}

      {finished && (
        <div className="rounded-lg border border-gray-200 p-3 space-y-2">
          <div className={`text-sm ${finished.stage === "done" ? "text-gray-800" : "text-red-600"}`}>
            {finished.stage === "done"
              ? t(`training.outcome.${finished.outcome ?? "kept"}`)
              : finished.stage === "cancelled"
              ? t("training.cancelled")
              : t("training.failed", { error: finished.error ?? "" })}
          </div>
          {finished.evaluation && <EvaluationView ev={finished.evaluation} />}
          {finished.elapsedMs > 0 && <div className="text-[11px] text-gray-400">{t("training.took", { time: formatDuration(finished.elapsedMs) })}</div>}
        </div>
      )}

      {status.adapterNotice && <p className="text-xs text-amber-700">{t("training.adapterNotice", { reason: status.adapterNotice })}</p>}

      <div>
        <div className="flex items-center justify-between">
          <h4 className="text-xs font-semibold text-gray-500 uppercase tracking-wider">{t("training.adapters")}</h4>
          {status.activeAdapter && (
            <button
              onClick={handleRollback}
              disabled={busy !== null || running}
              className="px-3 py-1.5 text-xs rounded-lg bg-gray-100 text-gray-700 hover:bg-gray-200 disabled:opacity-50"
            >
              {t("training.rollback")}
            </button>
          )}
        </div>
        {status.adapters.length === 0 ? (
          <p className="text-xs text-gray-500 mt-1">{t("training.noAdapters")}</p>
        ) : (
          <ul>
            {status.adapters.map((a) => (
              <li key={a.id} className="py-3 border-t border-gray-100 first:border-t-0 space-y-2">
                <div className="flex items-start justify-between gap-3">
                  <div className="min-w-0">
                    <div className="text-sm font-medium text-gray-800 truncate">
                      {a.name}
                      {a.active && (
                        <span className="ml-2 text-[10px] uppercase tracking-wide bg-green-50 text-green-700 px-1.5 py-0.5 rounded">
                          {t("training.active")}
                        </span>
                      )}
                    </div>
                    <div className="text-xs text-gray-500">
                      {t(`training.origin.${a.origin}`)} · {a.baseModelName} · {formatBytes(a.adapterSize)} · {a.createdAt.slice(0, 10)}
                    </div>
                    <div className="text-xs mt-0.5">
                      {!a.baseInstalled ? (
                        <span className="text-amber-700">{t("training.baseMissing")}</span>
                      ) : !a.evaluation ? (
                        <span className="text-gray-500">{t("training.notEvaluated")}</span>
                      ) : a.evaluation.passed ? (
                        <span className="text-green-700">{t("training.passed")}</span>
                      ) : (
                        <span className="text-red-600">{t("training.notPassed")}</span>
                      )}
                    </div>
                  </div>
                  <div className="flex-shrink-0 flex flex-wrap justify-end gap-2">
                    {!a.active && a.activatable && (
                      <button
                        onClick={() => handleActivate(a)}
                        disabled={busy !== null || running}
                        className="px-3 py-1.5 text-xs rounded-lg bg-blue-50 text-blue-600 hover:bg-blue-100 disabled:opacity-50"
                      >
                        {t("training.activate")}
                      </button>
                    )}
                    {a.baseInstalled && (
                      <button
                        onClick={() => handleEvaluate(a)}
                        disabled={busy !== null || running}
                        className="px-3 py-1.5 text-xs rounded-lg bg-gray-100 text-gray-700 hover:bg-gray-200 disabled:opacity-50"
                      >
                        {t("training.evaluate")}
                      </button>
                    )}
                    <button
                      onClick={() => handleExport(a)}
                      disabled={busy !== null}
                      className="px-3 py-1.5 text-xs rounded-lg bg-gray-100 text-gray-700 hover:bg-gray-200 disabled:opacity-50"
                    >
                      {t("training.export")}
                    </button>
                    <button
                      onClick={() => handleDelete(a)}
                      disabled={busy !== null || running}
                      className="px-3 py-1.5 text-xs rounded-lg bg-red-50 text-red-600 hover:bg-red-100 disabled:opacity-50"
                    >
                      {t("ai.delete")}
                    </button>
                  </div>
                </div>
                {a.evaluation ? (
                  <EvaluationView ev={a.evaluation} />
                ) : (
                  a.reportedEvaluation && <EvaluationView ev={a.reportedEvaluation} reported />
                )}
              </li>
            ))}
          </ul>
        )}
        <button
          onClick={handleImport}
          disabled={busy !== null || running}
          className="mt-2 px-4 py-2 bg-blue-50 text-blue-600 text-sm rounded-lg hover:bg-blue-100 disabled:opacity-50"
        >
          {t("training.import")}
        </button>
      </div>

      {notice && <p className="text-xs text-green-700">{notice}</p>}
      {error && <p className="text-xs text-red-600 break-words">{error}</p>}
    </div>
  );
}
