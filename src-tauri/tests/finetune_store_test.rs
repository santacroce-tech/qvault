//! Phase 5 storage: the v1 → v2 migration (training-run history), runs
//! left "running" by a crash, and loading the review history the dataset
//! is built from.

use std::path::PathBuf;

use app_lib::finetune::{dataset, store};
use app_lib::storage::database::{Database, SCHEMA_VERSION};

fn tmp_db(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("qvault-ft-{}-{}", tag, uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&d).unwrap();
    d.join("qvault.db")
}

#[test]
fn phase4_database_upgrades_to_v2() {
    let path = tmp_db("migrate");
    {
        // A database as Phase 4 left it (user_version 1) with some data.
        let db = Database::open(&path).unwrap();
        db.insert_document("d1", "a.pdf", "pdf", "h1", 1, "/x").unwrap();
        db.insert_redaction("r1", "d1", 0, 0, 12, "Maria Santos", "[N]", "PersonName", "heuristic", 0.8).unwrap();
        db.with_conn(|c| c.execute_batch("DROP TABLE finetune_runs; PRAGMA user_version = 1;")).unwrap();
        assert_eq!(db.schema_version().unwrap(), 1);
    }
    let db = Database::open(&path).unwrap();
    assert_eq!(db.schema_version().unwrap(), SCHEMA_VERSION);
    assert_eq!(SCHEMA_VERSION, 2);
    assert_eq!(db.get_redactions("d1").unwrap().len(), 1, "old data intact");
    assert!(db.get_finetune_runs(10).unwrap().is_empty());

    db.insert_finetune_run("run1", "train", "qwen3-1.7b-q8_0").unwrap();
    db.insert_finetune_run("run2", "evaluate", "qwen3-1.7b-q8_0").unwrap();
    db.finish_finetune_run("run2", "completed", Some("kept"), Some("a1"), &serde_json::json!({"trainExamples": 40, "f1": 0.9})).unwrap();
    drop(db);
    // Re-open: idempotent, and the run that was still "running" is marked
    // interrupted (a run cannot survive a restart).
    let db = Database::open(&path).unwrap();
    assert_eq!(db.schema_version().unwrap(), SCHEMA_VERSION);
    let runs = db.get_finetune_runs(10).unwrap();
    let r1 = runs.iter().find(|r| r.id == "run1").unwrap();
    assert_eq!(r1.status, "interrupted");
    assert!(r1.finished_at.is_some());
    let r2 = runs.iter().find(|r| r.id == "run2").unwrap();
    assert_eq!((r2.status.as_str(), r2.outcome.as_deref(), r2.adapter_id.as_deref()), ("completed", Some("kept"), Some("a1")));
    assert_eq!(r2.metrics.as_ref().unwrap()["trainExamples"], 40);
}

#[test]
fn review_history_loads_for_the_dataset() {
    let db = Database::open(&tmp_db("load")).unwrap();
    let text = "The Client, Maria Santos, agrees with Acme Holdings LLC. The Effective Date is above.";
    for (id, hash) in [("d1", "h1"), ("d2", "h2"), ("d3", "h3")] {
        db.insert_document(id, &format!("{}.pdf", id), "pdf", hash, 1, "/x").unwrap();
        db.insert_document_page(id, 0, text).unwrap();
        let at = |s: &str| text.find(s).unwrap() as i32;
        db.insert_redaction(&format!("{}-a", id), id, 0, at("Maria Santos"), at("Maria Santos") + 12, "Maria Santos", "[N]", "PersonName", "heuristic", 0.8).unwrap();
        db.insert_redaction(&format!("{}-b", id), id, 0, at("Effective Date"), at("Effective Date") + 14, "Effective Date", "[N]", "PersonName", "heuristic", 0.6).unwrap();
        db.update_redaction_status(&format!("{}-a", id), "approved", None).unwrap();
        if id != "d3" {
            db.update_redaction_status(&format!("{}-b", id), "rejected", None).unwrap();
        }
    }
    // A decision on a page without stored text makes d2 unusable.
    db.insert_redaction("d2-c", "d2", 4, 0, 5, "Bobby", "[N]", "PersonName", "manual", 1.0).unwrap();
    db.update_redaction_status("d2-c", "approved", None).unwrap();

    let docs = store::load_reviewed(&db).unwrap();
    assert_eq!(docs.len(), 3);
    let ds = dataset::build(&docs);
    assert_eq!(ds.stats.documents_used, 1, "only d1 is fully reviewed with placeable text");
    assert_eq!(ds.stats.documents_pending, 2);
    let ex: Vec<_> = ds.train.iter().chain(ds.validation.iter()).collect();
    assert_eq!(ex.len(), 1);
    assert_eq!(ex[0].items, vec![("Maria Santos".to_string(), "PersonName".to_string())]);
}
