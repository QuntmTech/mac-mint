//! Runs a reviewed plan: each item is checked again right before it moves (still there, same
//! item, still allowed, nothing using it), moved to the Recycle Bin, and recorded. A journal is
//! written before every move, so an interrupted run can still be explained and restored.
use crate::fs::{identity, measure};
use crate::plan::{ItemKind, OperationPlan, PlanItem};
use crate::process::{conflict, ProcessSource};
use crate::safety::{Decision, SafetyPolicy};
use crate::trash::{TrashReceipt, TrashService};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum OutcomeStatus {
    Moved,
    Skipped,
    Failed,
    NotAttempted,
    /// The move had started when MacMint stopped; resolved on the next launch.
    InFlight,
    /// Interrupted before the result could be recorded. Never shown as moved.
    Uncertain,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ItemOutcome {
    pub item: PlanItem,
    pub status: OutcomeStatus,
    pub message: Option<String>,
    pub receipt: Option<TrashReceipt>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OperationReport {
    pub id: String,
    pub title: String,
    pub started_at: u64,
    pub finished_at: Option<u64>,
    pub outcomes: Vec<ItemOutcome>,
    pub cancelled: bool,
    pub interrupted: bool,
}

impl OperationReport {
    pub fn moved(&self) -> impl Iterator<Item = &ItemOutcome> {
        self.outcomes.iter().filter(|o| o.status == OutcomeStatus::Moved)
    }
    pub fn bytes_moved(&self) -> u64 {
        self.moved().filter_map(|o| o.receipt.as_ref()).map(|r| r.bytes).sum()
    }
    /// Honest summary: space comes back only when the Recycle Bin is emptied.
    pub fn summary(&self) -> String {
        let n = self.moved().count();
        let skipped = self.outcomes.iter().filter(|o| matches!(o.status, OutcomeStatus::Skipped | OutcomeStatus::Failed)).count();
        let mut s = format!(
            "{n} item{} {} in the Recycle Bin · {}",
            if n == 1 { "" } else { "s" },
            if n == 1 { "is" } else { "are" },
            crate::fs::format_bytes(self.bytes_moved())
        );
        if skipped > 0 {
            s.push_str(&format!(" · {skipped} left in place"));
        }
        s
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Progress {
    pub completed: usize,
    pub total: usize,
    pub bytes_moved: u64,
}

pub struct Executor<'a> {
    pub policy: &'a SafetyPolicy,
    pub trash: &'a dyn TrashService,
    pub processes: &'a dyn ProcessSource,
    pub journal: Option<PathBuf>,
    pub excluded: Vec<PathBuf>,
}

impl<'a> Executor<'a> {
    pub fn run(&self, plan: &OperationPlan, cancel: &AtomicBool, mut progress: impl FnMut(Progress)) -> OperationReport {
        let mut report = OperationReport {
            id: format!("op-{}-{}", crate::fs::now_secs(), plan.items.len()),
            title: plan.title.clone(),
            started_at: crate::fs::now_secs(),
            finished_at: None,
            outcomes: plan.items.iter().map(|i| ItemOutcome { item: i.clone(), status: OutcomeStatus::NotAttempted, message: None, receipt: None }).collect(),
            cancelled: false,
            interrupted: false,
        };
        let mut journal = match Journal::start(self.journal.as_deref(), &report) {
            Ok(j) => j,
            Err(e) => {
                if let Some(first) = report.outcomes.first_mut() {
                    first.message = Some(format!("Couldn't record the move first, so nothing was moved: {e}"));
                }
                report.finished_at = Some(crate::fs::now_secs());
                return report;
            }
        };
        let plan_paths: HashSet<String> = plan.items.iter().map(|i| crate::fs::comparison_key(&i.path)).collect();
        let mut bytes_moved = 0u64;
        // One reading of what's running, refreshed every two seconds rather than per item.
        let mut snapshot: Option<(std::time::Instant, Result<Vec<crate::process::ActiveProcess>, String>)> = None;
        let mut processes = || {
            if snapshot.as_ref().map(|(t, _)| t.elapsed().as_secs() < 2) != Some(true) {
                snapshot = Some((std::time::Instant::now(), self.processes.processes()));
            }
            snapshot.as_ref().unwrap().1.clone()
        };
        for (index, item) in plan.items.iter().enumerate() {
            if cancel.load(Ordering::SeqCst) {
                report.cancelled = true;
                break;
            }
            progress(Progress { completed: index, total: plan.items.len(), bytes_moved });
            if let Some(reason) = self.validate(item, &processes(), None) {
                report.outcomes[index].status = OutcomeStatus::Skipped;
                report.outcomes[index].message = Some(reason);
                let _ = journal.outcome(index, &report.outcomes[index]);
                continue;
            }
            // Written before the move: if MacMint stops now, the next launch knows about it.
            report.outcomes[index].status = OutcomeStatus::InFlight;
            if let Err(e) = journal.outcome(index, &report.outcomes[index]) {
                report.outcomes[index].status = OutcomeStatus::NotAttempted;
                report.outcomes[index].message = Some(format!("Couldn't record the move first, so nothing was moved: {e}"));
                break;
            }
            // Sizing can take a while: check everything again after it, including that a
            // duplicate is still identical and another copy stays.
            let size = measure(&item.path, &[]).bytes;
            if let Some(reason) = self.validate(item, &processes(), Some(&plan_paths)) {
                report.outcomes[index].status = OutcomeStatus::Skipped;
                report.outcomes[index].message = Some(reason);
                let _ = journal.outcome(index, &report.outcomes[index]);
                continue;
            }
            match self.trash.trash(&item.path, size) {
                Ok(receipt) => {
                    bytes_moved += receipt.bytes;
                    report.outcomes[index].status = OutcomeStatus::Moved;
                    report.outcomes[index].receipt = Some(receipt);
                }
                Err(e) => {
                    report.outcomes[index].status = OutcomeStatus::Failed;
                    report.outcomes[index].message = Some(format!("Couldn't move it to the Recycle Bin: {e}"));
                }
            }
            let _ = journal.outcome(index, &report.outcomes[index]);
        }
        // One look at the Recycle Bin for the whole run: record each item's id for Restore.
        let moved: Vec<usize> = (0..report.outcomes.len()).filter(|i| report.outcomes[*i].status == OutcomeStatus::Moved).collect();
        let mut receipts: Vec<TrashReceipt> = moved.iter().filter_map(|i| report.outcomes[*i].receipt.clone()).collect();
        if receipts.iter().any(|r| r.trash_id.is_none()) {
            self.trash.resolve_ids(&mut receipts);
            for (index, receipt) in moved.iter().zip(receipts) {
                if receipt.trash_id.is_none() {
                    report.outcomes[*index].message = Some("Windows moved it, but MacMint couldn't find it in the Recycle Bin afterwards. Check there before emptying it.".into());
                }
                report.outcomes[*index].receipt = Some(receipt);
                let _ = journal.outcome(*index, &report.outcomes[*index]);
            }
        }
        report.finished_at = Some(crate::fs::now_secs());
        progress(Progress { completed: plan.items.len(), total: plan.items.len(), bytes_moved });
        let _ = journal.finish(&report);
        report
    }

    /// A reason to leave the item in place, or None to move it. `final_check` carries the paths
    /// of everything in the plan and turns on the content checks done right before a move.
    fn validate(&self, item: &PlanItem, processes: &Result<Vec<crate::process::ActiveProcess>, String>, final_check: Option<&HashSet<String>>) -> Option<String> {
        if self.excluded.iter().any(|x| crate::fs::is_inside_or_equal(&item.path, x) || crate::fs::is_inside_or_equal(x, &item.path)) {
            return Some("Excluded in Settings.".into());
        }
        if std::fs::symlink_metadata(&item.path).is_err() {
            return Some("No longer exists; it may already have been removed.".into());
        }
        if let Some(expected) = &item.identity {
            if identity(&item.path).as_ref() != Some(expected) {
                return Some("A different item is at this place now. Scan again before removing it.".into());
            }
        }
        let decision = match item.kind {
            ItemKind::Cleanup { category, .. } => self.policy.cleanup(&item.path, category),
            ItemKind::ReviewedFile => self.policy.reviewed_file(&item.path),
            ItemKind::DeveloperArtifact => self.policy.developer_artifact(&item.path),
            ItemKind::AppLeftover => self.policy.app_leftover(&item.path),
        };
        if let Decision::Refused(reason) = decision {
            return Some(reason);
        }
        let busy = match processes {
            Ok(list) => conflict(&item.path, &item.owner_processes, item.project_folder.as_deref(), list),
            // Can't see what's running: anything an app or build tool might be using stays.
            Err(_) if !item.owner_processes.is_empty() || item.project_folder.is_some() => {
                Some("Couldn't confirm nothing is using it right now, so it was left in place.".into())
            }
            Err(_) => None,
        };
        if busy.is_some() {
            return busy;
        }
        match (final_check, &item.duplicate) {
            (Some(plan_paths), Some(evidence)) => still_a_spare_copy(&item.path, evidence, plan_paths),
            _ => None,
        }
    }
}

/// A duplicate only moves while it is still byte-for-byte what was compared, and while another
/// identical copy that isn't being moved in the same run still exists.
fn still_a_spare_copy(path: &Path, evidence: &crate::plan::DuplicateEvidence, plan_paths: &HashSet<String>) -> Option<String> {
    let same = |p: &Path| {
        !crate::fs::is_link(p)
            && std::fs::metadata(p).map(|m| m.is_file() && m.len() == evidence.bytes).unwrap_or(false)
            && crate::storage::hash_file(p, None).as_deref() == Some(evidence.sha256.as_str())
    };
    if !same(path) {
        return Some("This file changed after it was compared, so it may no longer be a copy. Scan again.".into());
    }
    let kept = evidence.other_copies.iter().any(|c| !plan_paths.contains(&crate::fs::comparison_key(c)) && same(c));
    if kept { None } else { Some("No identical copy would be left, so this one stays.".into()) }
}

/// The operation's journal: one line when it starts, then one short line per event, each
/// flushed to disk before the move it describes. Appending keeps a run of thousands of items
/// fast; the old way rewrote the whole record for every item.
struct Journal {
    file: Option<std::fs::File>,
}

impl Journal {
    fn start(path: Option<&Path>, report: &OperationReport) -> Result<Self, String> {
        let Some(path) = path else { return Ok(Self { file: None }) };
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let mut journal = Self { file: Some(std::fs::File::create(path).map_err(|e| e.to_string())?) };
        journal.line(&serde_json::json!({ "start": report }), true)?;
        Ok(journal)
    }

    fn line(&mut self, value: &serde_json::Value, everything: bool) -> Result<(), String> {
        use std::io::Write;
        let Some(file) = self.file.as_mut() else { return Ok(()) };
        let mut bytes = serde_json::to_vec(value).map_err(|e| e.to_string())?;
        bytes.push(b'\n');
        file.write_all(&bytes).map_err(|e| e.to_string())?;
        if everything { file.sync_all() } else { file.sync_data() }.map_err(|e| e.to_string())
    }

    fn outcome(&mut self, index: usize, outcome: &ItemOutcome) -> Result<(), String> {
        self.line(&serde_json::json!({ "i": index, "status": outcome.status, "message": outcome.message, "receipt": outcome.receipt }), false)
    }

    fn finish(&mut self, report: &OperationReport) -> Result<(), String> {
        self.line(&serde_json::json!({ "finished": report.finished_at, "cancelled": report.cancelled }), true)
    }
}

/// Write to a temporary file, flush, then replace: a crash never leaves half a file.
pub fn write_durably(path: &Path, data: &[u8]) -> Result<(), String> {
    use std::io::Write;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let tmp = path.with_extension("tmp");
    let mut f = std::fs::File::create(&tmp).map_err(|e| e.to_string())?;
    f.write_all(data).map_err(|e| e.to_string())?;
    f.sync_all().map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, path).map_err(|e| e.to_string())
}

/// After a crash: anything still in flight becomes "uncertain" (never "moved") and is kept for
/// History, so the person can check the Recycle Bin. Reads the line-by-line journal, and the
/// single-record journal written by builds up to 330.
pub fn recover_journal(path: &Path) -> Option<OperationReport> {
    let data = std::fs::read(path).ok()?;
    let mut report: OperationReport = match serde_json::from_slice(&data) {
        Ok(old_format) => old_format,
        Err(_) => {
            let text = String::from_utf8_lossy(&data);
            let mut lines = text.lines();
            let first: serde_json::Value = serde_json::from_str(lines.next()?).ok()?;
            let mut report: OperationReport = serde_json::from_value(first.get("start")?.clone()).ok()?;
            // A half-written last line (the crash itself) is simply not applied.
            for event in lines.filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok()) {
                if let Some(index) = event.get("i").and_then(|i| i.as_u64()).map(|i| i as usize) {
                    let Some(outcome) = report.outcomes.get_mut(index) else { continue };
                    if let Ok(status) = serde_json::from_value(event["status"].clone()) {
                        outcome.status = status;
                        outcome.message = event["message"].as_str().map(String::from);
                        outcome.receipt = serde_json::from_value(event["receipt"].clone()).ok().flatten();
                    }
                } else if event.get("finished").is_some() {
                    report.finished_at = event["finished"].as_u64();
                    report.cancelled = event["cancelled"].as_bool().unwrap_or(false);
                }
            }
            report
        }
    };
    for o in &mut report.outcomes {
        if o.status == OutcomeStatus::InFlight {
            o.status = OutcomeStatus::Uncertain;
            o.message = Some("MacMint stopped while moving this. Check the Recycle Bin.".into());
        }
    }
    if report.finished_at.is_none() {
        report.interrupted = true;
    }
    Some(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{CleanupCategory, Risk};
    use crate::paths::KnownFolders;
    use crate::process::{ActiveProcess, FixedProcesses};
    use crate::trash::FolderTrash;

    fn setup() -> (tempfile::TempDir, SafetyPolicy, FolderTrash) {
        let dir = tempfile::tempdir().unwrap();
        let folders = KnownFolders::under(dir.path());
        std::fs::create_dir_all(&folders.temp).unwrap();
        let trash = FolderTrash { folder: dir.path().join("RecycleBin") };
        (dir, SafetyPolicy::new(folders), trash)
    }

    fn temp_item(dir: &Path, name: &str, owners: Vec<String>) -> PlanItem {
        let path = dir.join("AppData/Local/Temp").join(name);
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(path.join("f.bin"), vec![1u8; 2048]).unwrap();
        PlanItem {
            id: name.into(),
            name: name.into(),
            identity: identity(&path),
            path,
            kind: ItemKind::Cleanup { category: CleanupCategory::TempFiles, risk: Risk::Safe },
            expected_bytes: 2048,
            reason: "t".into(),
            source: "t".into(),
            needs_attention: false,
            owner_processes: owners,
            project_folder: None,
            duplicate: None,
        }
    }

    #[test]
    fn moves_to_the_recycle_bin_and_restores() {
        let (dir, policy, trash) = setup();
        let item = temp_item(dir.path(), "setup1", vec![]);
        let plan = crate::plan::plan("t", vec![item.clone()], &[]);
        let exec = Executor { policy: &policy, trash: &trash, processes: &FixedProcesses(vec![]), journal: Some(dir.path().join("journal.json")), excluded: vec![] };
        let report = exec.run(&plan, &AtomicBool::new(false), |_| {});
        assert_eq!(report.outcomes[0].status, OutcomeStatus::Moved);
        assert!(!item.path.exists());
        assert!(report.summary().contains("in the Recycle Bin"));
        trash.restore(report.outcomes[0].receipt.as_ref().unwrap()).unwrap();
        assert!(item.path.join("f.bin").exists());
    }

    #[test]
    fn open_owner_replaced_item_and_refused_paths_stay() {
        let (dir, policy, trash) = setup();
        let owned = temp_item(dir.path(), "owned", vec!["app.exe".into()]);
        let mut replaced = temp_item(dir.path(), "replaced", vec![]);
        replaced.identity = Some("d:0".into());
        let mut outside = temp_item(dir.path(), "outside", vec![]);
        outside.path = dir.path().join("Documents/notes");
        std::fs::create_dir_all(&outside.path).unwrap();
        let plan = crate::plan::plan("t", vec![owned.clone(), replaced.clone(), outside.clone()], &[]);
        let procs = FixedProcesses(vec![ActiveProcess { pid: 1, name: "app.exe".into(), working_directory: None, exe: None }]);
        let exec = Executor { policy: &policy, trash: &trash, processes: &procs, journal: None, excluded: vec![] };
        let report = exec.run(&plan, &AtomicBool::new(false), |_| {});
        assert!(report.outcomes.iter().all(|o| o.status == OutcomeStatus::Skipped));
        assert!(owned.path.exists() && replaced.path.exists() && outside.path.exists());
    }

    #[test]
    fn an_interrupted_journal_is_recovered_as_uncertain() {
        let (dir, _policy, _trash) = setup();
        let item = temp_item(dir.path(), "x", vec![]);
        let report = OperationReport {
            id: "op".into(), title: "t".into(), started_at: 1, finished_at: None,
            outcomes: vec![ItemOutcome { item, status: OutcomeStatus::InFlight, message: None, receipt: None }],
            cancelled: false, interrupted: false,
        };
        let path = dir.path().join("journal.json");
        write_durably(&path, &serde_json::to_vec(&report).unwrap()).unwrap();
        let recovered = recover_journal(&path).unwrap();
        assert_eq!(recovered.outcomes[0].status, OutcomeStatus::Uncertain);
        assert!(recovered.interrupted);
    }

    #[test]
    fn the_journal_replays_line_by_line_and_survives_a_torn_last_line() {
        let (dir, policy, trash) = setup();
        let a = temp_item(dir.path(), "a", vec![]);
        let b = temp_item(dir.path(), "b", vec![]);
        let plan = crate::plan::plan("t", vec![a.clone(), b.clone()], &[]);
        let journal = dir.path().join("journal.json");
        let exec = Executor { policy: &policy, trash: &trash, processes: &FixedProcesses(vec![]), journal: Some(journal.clone()), excluded: vec![] };
        let report = exec.run(&plan, &AtomicBool::new(false), |_| {});
        let replayed = recover_journal(&journal).unwrap();
        assert_eq!(replayed.outcomes.iter().map(|o| o.status).collect::<Vec<_>>(), vec![OutcomeStatus::Moved, OutcomeStatus::Moved]);
        assert_eq!(replayed.outcomes[1].receipt, report.outcomes[1].receipt);
        assert!(!replayed.interrupted);
        // Cut the record off in the middle of the second item's result, as a crash would.
        let text = std::fs::read_to_string(&journal).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        let torn = format!("{}\n{}\n{}\n{}\n{}", lines[0], lines[1], lines[2], lines[3], &lines[4][..lines[4].len() / 2]);
        std::fs::write(&journal, torn).unwrap();
        let crashed = recover_journal(&journal).unwrap();
        assert_eq!(crashed.outcomes[0].status, OutcomeStatus::Moved);
        assert_eq!(crashed.outcomes[1].status, OutcomeStatus::Uncertain, "in flight when it stopped: never shown as moved");
        assert!(crashed.interrupted);
    }

    #[test]
    fn a_duplicate_moves_only_while_identical_and_one_copy_stays() {
        let dir = tempfile::tempdir().unwrap();
        let folders = KnownFolders::under(dir.path());
        std::fs::create_dir_all(dir.path().join("Documents")).unwrap();
        std::fs::create_dir_all(dir.path().join("Desktop")).unwrap();
        let data = vec![5u8; 1_200_000];
        for p in ["Documents/a.bin", "Desktop/a copy.bin", "Desktop/a copy 2.bin"] {
            std::fs::write(dir.path().join(p), &data).unwrap();
        }
        let policy = SafetyPolicy::new(folders);
        let trash = FolderTrash { folder: dir.path().join("RecycleBin") };
        let exec = Executor { policy: &policy, trash: &trash, processes: &FixedProcesses(vec![]), journal: None, excluded: vec![] };
        let groups = crate::storage::duplicates(&policy, &[], &AtomicBool::new(false)).value;
        let item = |name: &str| groups[0].files.iter().find(|f| f.candidate.name == name).unwrap().item.clone();

        // Every copy picked: none may go, because no identical copy would be left.
        let all = crate::plan::plan("t", vec![item("a.bin"), item("a copy.bin"), item("a copy 2.bin")], &[]);
        let report = exec.run(&all, &AtomicBool::new(false), |_| {});
        assert!(report.outcomes.iter().all(|o| o.status == OutcomeStatus::Skipped));

        // Edited in place after the comparison: same file, new contents. It stays.
        let edited = dir.path().join("Desktop/a copy.bin");
        let mut changed = data.clone();
        changed[10] = 9;
        std::fs::write(&edited, &changed).unwrap();
        let report = exec.run(&crate::plan::plan("t", vec![item("a copy.bin")], &[]), &AtomicBool::new(false), |_| {});
        assert_eq!(report.outcomes[0].status, OutcomeStatus::Skipped);
        assert!(report.outcomes[0].message.as_ref().unwrap().contains("changed"));
        assert!(edited.exists());

        // A real spare copy with an untouched original goes to the Recycle Bin.
        let report = exec.run(&crate::plan::plan("t", vec![item("a copy 2.bin")], &[]), &AtomicBool::new(false), |_| {});
        assert_eq!(report.outcomes[0].status, OutcomeStatus::Moved);
        assert!(dir.path().join("Documents/a.bin").exists());
    }
}
