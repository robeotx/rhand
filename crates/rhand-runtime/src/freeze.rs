//! Freeze verified user scopes and retain a receipt for host-approved manual release.
use crate::{scope, store, RunStore};
use rhand_core::RhandError;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::process::Command;

const MAX_ROUNDS: usize = 4;
const COVERAGE: &str = "Coverage unverified beyond the listed scopes. Untagged legacy, heavy, inherited and shared scopes are outside this operation. Missing, unreadable or changing process environments cannot establish coverage.";
const MANUAL_POLICY: &str = "Host-approved manual thaw only. Before running each line, the host owner must recheck the same live InvocationID and separately clear any watcher or manual hold. A transition observed around the freeze request is receipt evidence, not proof of exclusive ownership.";

#[derive(Clone, Serialize)]
pub struct VerifiedScope {
    pub unit: String,
    pub invocation_id: String,
}

#[derive(Serialize)]
pub struct ThawCandidate {
    #[serde(flatten)]
    pub scope: VerifiedScope,
    pub command: String,
}

#[derive(Serialize)]
pub struct UncoveredProcess {
    pub pid: u32,
    pub cgroup: String,
}

#[derive(Serialize)]
pub struct Receipt {
    pub run_id: String,
    pub partial: bool,
    pub coverage: &'static str,
    pub frozen: Vec<VerifiedScope>,
    pub pre_existing: Vec<VerifiedScope>,
    pub uncovered: Vec<UncoveredProcess>,
    pub errors: Vec<String>,
    pub manual_thaw_policy: &'static str,
    pub manual_thaw: Vec<ThawCandidate>,
    pub record_path: PathBuf,
}

impl Receipt {
    fn save(&self) -> Result<(), RhandError> {
        store::write_atomic(&self.record_path, &serde_json::to_vec_pretty(self)?)
    }

    fn verified(&mut self, paused: &BTreeMap<String, (Unit, bool)>, supervisor: &str) {
        self.frozen.clear();
        self.pre_existing.clear();
        for (unit, pre_existing) in paused.values() {
            if *pre_existing {
                self.pre_existing.push(unit.identity.clone());
            } else {
                self.frozen.push(unit.identity.clone());
            }
        }
        self.manual_thaw = self
            .frozen
            .iter()
            .cloned()
            .map(|scope| ThawCandidate {
                command: format!("systemctl --user thaw {}", scope.unit),
                scope,
            })
            .collect();
        self.manual_thaw
            .sort_by_key(|candidate| candidate.scope.unit == supervisor);
    }
}

struct Unit {
    identity: VerifiedScope,
    cgroup: String,
    description: String,
    freezer: String,
}

fn systemctl(args: &[&str]) -> Result<String, String> {
    let output = Command::new("systemctl")
        .args(["--user", "--no-ask-password", "--no-pager"])
        .args(args)
        .output()
        .map_err(|e| format!("systemctl {}: {e}", args.join(" ")))?;
    if !output.status.success() {
        return Err(format!(
            "systemctl {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    String::from_utf8(output.stdout).map_err(|e| format!("invalid systemctl output: {e}"))
}

fn inspect(name: &str) -> Result<Option<Unit>, String> {
    let output = systemctl(&[
        "show",
        "--property=Id,LoadState,ActiveState,InvocationID,ControlGroup,Description,FreezerState",
        "--",
        name,
    ])?;
    let fields: BTreeMap<_, _> = output
        .lines()
        .filter_map(|line| line.split_once('='))
        .collect();
    if fields.get("LoadState") == Some(&"not-found")
        || fields.get("ActiveState") == Some(&"inactive")
    {
        return Ok(None);
    }
    let group = fields.get("ControlGroup").copied().unwrap_or_default();
    let instance = fields.get("InvocationID").copied().unwrap_or_default();
    if fields.get("Id") != Some(&name)
        || fields.get("ActiveState") != Some(&"active")
        || !group.starts_with('/')
        || !group.ends_with(&format!("/{name}"))
        || instance.len() != 32
        || !instance.bytes().all(|byte| byte.is_ascii_hexdigit())
        || instance.bytes().all(|byte| byte == b'0')
    {
        return Err(format!(
            "{name}: cannot verify a live scope with a nonempty InvocationID and cgroup"
        ));
    }
    Ok(Some(Unit {
        identity: VerifiedScope {
            unit: name.into(),
            invocation_id: instance.into(),
        },
        cgroup: group.into(),
        description: fields
            .get("Description")
            .copied()
            .unwrap_or_default()
            .into(),
        freezer: fields
            .get("FreezerState")
            .copied()
            .unwrap_or_default()
            .into(),
    }))
}

fn tagged(marker: &str) -> Result<BTreeMap<String, Unit>, String> {
    let listed = systemctl(&[
        "list-units",
        "--type=scope",
        "--state=active",
        "--no-legend",
        "--plain",
        "--full",
        "--",
        "safe-run-*.scope",
    ])?;
    let mut units = BTreeMap::new();
    for name in listed
        .lines()
        .filter_map(|line| line.split_whitespace().next())
    {
        if !name
            .strip_prefix("safe-run-")
            .and_then(|name| name.strip_suffix(".scope"))
            .is_some_and(|label| {
                !label.is_empty()
                    && label
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            })
        {
            continue;
        }
        if let Some(unit) = inspect(name)? {
            if unit.description == marker {
                units.insert(name.into(), unit);
            }
        }
    }
    Ok(units)
}

fn recheck(unit: &Unit) -> Result<Unit, String> {
    let name = &unit.identity.unit;
    let current = inspect(name)?.ok_or_else(|| format!("{name}: scope vanished"))?;
    if current.identity.invocation_id != unit.identity.invocation_id
        || current.cgroup != unit.cgroup
        || current.description != unit.description
    {
        return Err(format!(
            "{name}: scope identity changed (expected InvocationID {}, found {}); inspect it before taking further action",
            unit.identity.invocation_id, current.identity.invocation_id
        ));
    }
    Ok(current)
}

fn inside(group: &str, parent: &str) -> bool {
    group == parent
        || group
            .strip_prefix(parent)
            .is_some_and(|suffix| suffix.starts_with('/'))
}

fn pause(unit: &Unit, caller_group: &str) -> Result<(Unit, bool), String> {
    let name = &unit.identity.unit;
    if inside(caller_group, &unit.cgroup) {
        return Err(format!("{name}: call freeze from outside the target scope"));
    }
    let before = recheck(unit)?;
    if before.freezer == "frozen" {
        return Ok((before, true));
    }
    if before.freezer != "running" || unit.freezer == "frozen" {
        return Err(format!(
            "{name}: FreezerState changed or is not running ({})",
            before.freezer
        ));
    }
    let requested = scope::control(&["freeze", "--", name]);
    let after = recheck(unit);
    requested?;
    let after = after?;
    if after.freezer != "frozen" {
        return Err(format!(
            "{name}: expected FreezerState=frozen after freeze, got {:?}",
            after.freezer
        ));
    }
    Ok((after, false))
}

fn uncovered(
    run_id: &str,
    scopes: &BTreeSet<String>,
) -> Result<Vec<UncoveredProcess>, std::io::Error> {
    let marker = format!("RHAND_RUN_ID={run_id}");
    let uid = unsafe { libc::geteuid() };
    let mut found = Vec::new();
    for entry in std::fs::read_dir("/proc")?.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        let path = entry.path();
        if !path.metadata().is_ok_and(|md| md.uid() == uid) {
            continue;
        }
        let Some(start) = store::proc_start_time(pid) else {
            continue;
        };
        let Ok(env) = std::fs::read(path.join("environ")) else {
            continue;
        };
        if !env
            .split(|byte| *byte == 0)
            .any(|field| field == marker.as_bytes())
        {
            continue;
        }
        let Some(cgroup) = scope::process_cgroup(pid) else {
            continue;
        };
        if store::same_process(pid, Some(start))
            && !scopes.iter().any(|parent| inside(&cgroup, parent))
        {
            found.push(UncoveredProcess { pid, cgroup });
        }
    }
    found.sort_by_key(|process| process.pid);
    Ok(found)
}

pub fn freeze(store: &RunStore, run_id: &str) -> Result<Receipt, RhandError> {
    let refuse = |reason: String| RhandError::Config(format!("freeze_unverified: {reason}"));
    if !ulid::Ulid::from_string(run_id).is_ok_and(|id| id.to_string() == run_id) {
        return Err(refuse(
            "give the full canonical run ID from `rhand runs`".into(),
        ));
    }
    let handle = store.open(run_id)?;
    let owned_group = scope::live_independent_cgroup(&handle)?;
    let supervisor = format!("rhand-{run_id}.scope");
    let unit = inspect(&supervisor).map_err(refuse)?.filter(|unit| unit.cgroup == owned_group)
        .ok_or_else(|| refuse(format!("{supervisor}: live manager cgroup differs from recorded custody; check `rhand status {run_id}`")))?;
    let caller_group = scope::process_cgroup(std::process::id()).ok_or_else(|| {
        refuse("cannot verify caller cgroup; run from an independent Linux shell".into())
    })?;
    if inside(&caller_group, &owned_group) {
        return Err(refuse(
            "call freeze from outside the target run's scope".into(),
        ));
    }
    let lock = store::open_private_append(&handle.dir.join("freeze.lock"))?;
    // Keep the same lock inode for competing local freeze commands.
    if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        return Err(refuse(format!(
            "cannot lock {}: {}. Check for another freeze in progress",
            handle.dir.join("freeze.lock").display(),
            std::io::Error::last_os_error()
        )));
    }

    let mut receipt = Receipt {
        run_id: run_id.into(),
        partial: true,
        coverage: COVERAGE,
        frozen: Vec::new(),
        pre_existing: Vec::new(),
        uncovered: Vec::new(),
        errors: Vec::new(),
        manual_thaw_policy: MANUAL_POLICY,
        manual_thaw: Vec::new(),
        record_path: handle
            .dir
            .join(format!("freeze-{}.json", ulid::Ulid::new())),
    };
    receipt.save()?;
    let mut paused = BTreeMap::new();
    let mut groups = BTreeSet::from([owned_group]);
    match pause(&unit, &caller_group) {
        Ok(pause) => {
            paused.insert(supervisor.clone(), pause);
        }
        Err(error) => receipt.errors.push(error),
    }
    if !paused.is_empty() {
        save_progress(&mut receipt, &paused, &supervisor);
        let marker = format!("safe-run [rhand-run={run_id}]");
        let mut attempted = BTreeMap::new();
        let mut previous = None;
        let mut stable = false;
        for _ in 0..MAX_ROUNDS {
            let units = match tagged(&marker) {
                Ok(units) => units,
                Err(error) => {
                    receipt.errors.push(error);
                    break;
                }
            };
            let instances: BTreeMap<_, _> = units
                .iter()
                .map(|(name, unit)| (name.clone(), unit.identity.invocation_id.clone()))
                .collect();
            if previous.as_ref() == Some(&instances) {
                stable = true;
                break;
            }
            previous = Some(instances);
            for (name, unit) in units {
                groups.insert(unit.cgroup.clone());
                if let Some(original) = attempted.get(&name) {
                    if original != &unit.identity.invocation_id && paused.remove(&name).is_some() {
                        receipt
                            .errors
                            .push(format!("{name}: InvocationID changed during enumeration"));
                        save_progress(&mut receipt, &paused, &supervisor);
                    }
                    continue;
                }
                attempted.insert(name.clone(), unit.identity.invocation_id.clone());
                match pause(&unit, &caller_group) {
                    Ok(pause) => {
                        paused.insert(name, pause);
                        save_progress(&mut receipt, &paused, &supervisor);
                    }
                    Err(error) => receipt.errors.push(error),
                }
            }
        }
        if !stable {
            receipt.errors.push("tagged scope membership did not settle or could not be enumerated; inspect the verified scopes before proceeding".into());
        }
        paused.retain(|name, (unit, _)| match recheck(unit) {
            Ok(current) if current.freezer == "frozen" => true,
            Ok(current) => {
                receipt.errors.push(format!(
                    "{name}: final FreezerState is {:?}; omitted from receipt candidates",
                    current.freezer
                ));
                false
            }
            Err(error) => {
                receipt.errors.push(error);
                false
            }
        });
    }
    match uncovered(run_id, &groups) {
        Ok(processes) => receipt.uncovered = processes,
        Err(error) => receipt.errors.push(format!(
            "cannot scan own-UID processes for uncovered writers: {error}"
        )),
    }
    receipt.partial = !receipt.errors.is_empty() || !receipt.uncovered.is_empty();
    save_progress(&mut receipt, &paused, &supervisor);
    Ok(receipt)
}

fn save_progress(receipt: &mut Receipt, paused: &BTreeMap<String, (Unit, bool)>, supervisor: &str) {
    receipt.verified(paused, supervisor);
    if let Err(error) = receipt.save() {
        receipt.partial = true;
        receipt.errors.push(format!(
            "cannot write {}: {error}; retain this output for manual review",
            receipt.record_path.display()
        ));
    }
}
