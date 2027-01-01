//! Spec 01 and spec 04, Failure modes: a store that fails or holds chosen calls, wired into
//! `Wallet::start` only by the `fault-injection` feature, for the e2e scenarios that drive the
//! node's fail-stop.

use std::fmt;
use std::future::Future;
use std::num::{NonZeroUsize, ParseIntError};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tender_ldk_engine::io::{BatchKVStore, BatchOp};
use tender_ldk_engine::lightning::io;
use tender_ldk_engine::lightning::util::persist::{
    KVStore, PageToken, PaginatedKVStore, PaginatedListResponse,
};
use tokio::sync::oneshot;

/// The environment variable a start reads its plan from: rules separated by `;`.
pub const PLAN_VAR: &str = "TENDER_FAULTS";
/// The environment variable naming the directory a gate's files are in.
pub const DIR_VAR: &str = "TENDER_FAULTS_DIR";

/// How often a gate looks for its release file.
const POLL: Duration = Duration::from_millis(20);

/// A store call a rule can pick.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Op {
    List,
    Read,
    Remove,
    Write,
}

impl FromStr for Op {
    type Err = ();

    fn from_str(op: &str) -> Result<Self, ()> {
        match op {
            "list" => Ok(Self::List),
            "read" => Ok(Self::Read),
            "remove" => Ok(Self::Remove),
            "write" => Ok(Self::Write),
            _ => Err(()),
        }
    }
}

impl fmt::Display for Op {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::List => "list",
            Self::Read => "read",
            Self::Remove => "remove",
            Self::Write => "write",
        })
    }
}

/// What a rule does to the call it picks.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Action {
    /// Fails the call before it reaches the store.
    Fail,
    /// Lets the call reach the store, then fails it whatever the store answered.
    FailAfter,
    /// Holds the call: it writes `<gate>.parked` in the plan's directory, then waits for text in
    /// `<gate>.release`: `call` lets it reach the store, anything else fails it.
    Gate(String),
}

/// Picks the `nth` call of `op` on `primary/secondary/key`, or on any key when `key` is `None`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Rule {
    pub op: Op,
    pub primary: String,
    pub secondary: String,
    pub key: Option<String>,
    pub nth: NonZeroUsize,
    pub action: Action,
}

impl Rule {
    fn picks(&self, op: Op, primary: &str, secondary: &str, key: Option<&str>) -> bool {
        self.op == op
            && self.primary == primary
            && self.secondary == secondary
            && self.key.as_deref().is_none_or(|wanted| key == Some(wanted))
    }
}

/// A plan that cannot be read, which refuses the start.
#[derive(Debug, thiserror::Error)]
pub enum PlanError {
    #[error(
        "fault rule {rule:?}: unknown action {action:?}, expected fail, fail-after or gate:<name>"
    )]
    Action { rule: String, action: String },
    #[error("fault rule {rule:?} gates a call, but {DIR_VAR} is unset")]
    NoDir { rule: String },
    #[error("{PLAN_VAR} is not Unicode")]
    NotUnicode,
    #[error("fault rule {rule:?}: the call's ordinal {nth:?} is not a positive integer")]
    Nth {
        rule: String,
        nth: String,
        #[source]
        source: ParseIntError,
    },
    #[error("fault rule {rule:?}: unknown operation {op:?}, expected list, read, remove or write")]
    Op { rule: String, op: String },
    #[error("fault rule {rule:?}: expected `<op> <primary>/<secondary>/<key or *> <nth> <action>`")]
    Shape { rule: String },
}

/// The rules in `plan`: `<op> <primary>/<secondary>/<key or *> <nth> <action>`, separated by `;`.
///
/// # Errors
///
/// A rule is not of that shape, or names an unknown operation or action, or a zero ordinal.
pub fn parse(plan: &str) -> Result<Vec<Rule>, PlanError> {
    plan.split(';')
        .map(str::trim)
        .filter(|rule| !rule.is_empty())
        .map(parse_rule)
        .collect()
}

fn parse_rule(rule: &str) -> Result<Rule, PlanError> {
    let shape = || PlanError::Shape {
        rule: rule.to_string(),
    };
    let fields: Vec<&str> = rule.split_whitespace().collect();
    let [op, path, nth, action] = fields.as_slice() else {
        return Err(shape());
    };
    let path: Vec<&str> = path.split('/').collect();
    let [primary, secondary, key] = path.as_slice() else {
        return Err(shape());
    };
    Ok(Rule {
        op: op.parse().map_err(|()| PlanError::Op {
            rule: rule.to_string(),
            op: (*op).to_string(),
        })?,
        primary: (*primary).to_string(),
        secondary: (*secondary).to_string(),
        key: (*key != "*").then(|| (*key).to_string()),
        nth: nth.parse().map_err(|source| PlanError::Nth {
            rule: rule.to_string(),
            nth: (*nth).to_string(),
            source,
        })?,
        action: match *action {
            "fail" => Action::Fail,
            "fail-after" => Action::FailAfter,
            gate => match gate.strip_prefix("gate:") {
                Some(name) if !name.is_empty() => Action::Gate(name.to_string()),
                _ => {
                    return Err(PlanError::Action {
                        rule: rule.to_string(),
                        action: gate.to_string(),
                    });
                }
            },
        },
    })
}

/// A rule and how many calls it has matched.
struct Armed {
    rule: Rule,
    matched: usize,
}

/// What happens to one call.
enum Fault {
    Fail(io::Error),
    FailAfter(io::Error),
    Gate(oneshot::Receiver<Release>, io::Error),
    None,
}

/// What a test's release file lets a held call do.
enum Release {
    Call,
    Error,
}

/// `inner`, with each call a rule picks failed or held.
pub struct FaultyStore<S> {
    inner: Arc<S>,
    rules: Arc<Mutex<Vec<Armed>>>,
    dir: Option<PathBuf>,
}

impl<S> FaultyStore<S> {
    /// # Errors
    ///
    /// A rule gates a call but `dir` is `None`.
    pub fn new(inner: S, rules: Vec<Rule>, dir: Option<PathBuf>) -> Result<Self, PlanError> {
        if let (None, Some(rule)) = (
            &dir,
            rules
                .iter()
                .find(|rule| matches!(rule.action, Action::Gate(_))),
        ) {
            return Err(PlanError::NoDir {
                rule: format!("{} {}/{}", rule.op, rule.primary, rule.secondary),
            });
        }
        Ok(Self {
            inner: Arc::new(inner),
            rules: Arc::new(Mutex::new(
                rules
                    .into_iter()
                    .map(|rule| Armed { rule, matched: 0 })
                    .collect(),
            )),
            dir,
        })
    }

    /// `inner` with the plan in [`PLAN_VAR`] and the gate directory in [`DIR_VAR`].
    ///
    /// # Errors
    ///
    /// The plan is not Unicode or cannot be parsed, or gates a call with no directory.
    pub fn from_env(inner: S) -> Result<Self, PlanError> {
        let plan = match std::env::var(PLAN_VAR) {
            Ok(plan) => plan,
            Err(std::env::VarError::NotPresent) => String::new(),
            Err(std::env::VarError::NotUnicode(_)) => return Err(PlanError::NotUnicode),
        };
        Self::new(
            inner,
            parse(&plan)?,
            std::env::var_os(DIR_VAR).map(PathBuf::from),
        )
    }

    /// The fault for a call: the first rule whose `nth` matching call this is decides it. A
    /// rule after the one that decides does not count the call.
    fn fault(&self, op: Op, primary: &str, secondary: &str, key: Option<&str>) -> Fault {
        let mut rules = self.rules.lock().unwrap_or_else(PoisonError::into_inner);
        let action = rules.iter_mut().find_map(|armed| {
            if !armed.rule.picks(op, primary, secondary, key) {
                return None;
            }
            armed.matched += 1;
            (armed.matched == armed.rule.nth.get()).then(|| armed.rule.action.clone())
        });
        drop(rules);
        self.build_fault(action, op, primary, secondary, key)
    }

    /// Evaluates rules against each op in `ops` in order, stopping at the first op whose rule
    /// fires. That firing rule governs the entire atomic batch.
    fn batch_fault(&self, ops: &[BatchOp]) -> Fault {
        let mut rules = self.rules.lock().unwrap_or_else(PoisonError::into_inner);
        let hit = ops.iter().find_map(|op| {
            let (kind, primary, secondary, key) = match op {
                BatchOp::Put {
                    primary_namespace,
                    secondary_namespace,
                    key,
                    ..
                } => (
                    Op::Write,
                    primary_namespace.as_str(),
                    secondary_namespace.as_str(),
                    key.as_str(),
                ),
                BatchOp::Remove {
                    primary_namespace,
                    secondary_namespace,
                    key,
                } => (
                    Op::Remove,
                    primary_namespace.as_str(),
                    secondary_namespace.as_str(),
                    key.as_str(),
                ),
            };
            rules
                .iter_mut()
                .find_map(|armed| {
                    if !armed.rule.picks(kind, primary, secondary, Some(key)) {
                        return None;
                    }
                    armed.matched += 1;
                    (armed.matched == armed.rule.nth.get()).then(|| armed.rule.action.clone())
                })
                .map(|action| (kind, primary, secondary, key, action))
        });
        drop(rules);
        match hit {
            None => Fault::None,
            Some((kind, primary, secondary, key, action)) => {
                self.build_fault(Some(action), kind, primary, secondary, Some(key))
            }
        }
    }

    fn build_fault(
        &self,
        action: Option<Action>,
        op: Op,
        primary: &str,
        secondary: &str,
        key: Option<&str>,
    ) -> Fault {
        let injected = || {
            io::Error::new(
                io::ErrorKind::Other,
                format!(
                    "injected fault: {op} {primary}/{secondary}/{}",
                    key.unwrap_or("*")
                ),
            )
        };
        match (action, &self.dir) {
            (None, _) => Fault::None,
            // `new` refuses a gate with no directory.
            (Some(Action::Fail), _) | (Some(Action::Gate(_)), None) => Fault::Fail(injected()),
            (Some(Action::FailAfter), _) => Fault::FailAfter(injected()),
            (Some(Action::Gate(gate)), Some(dir)) => match held(dir, &gate) {
                Ok(released) => Fault::Gate(released, injected()),
                Err(error) => Fault::Fail(error),
            },
        }
    }
}

/// Marks `gate` parked in `dir`, then watches for its release from a thread of its own, off the
/// runtime, so a release reaches a call parked in `Handle::block_on`, which turns no driver. The
/// thread ends once the call is dropped.
fn held(dir: &Path, gate: &str) -> io::Result<oneshot::Receiver<Release>> {
    let (release, released) = oneshot::channel();
    let file = dir.join(format!("{gate}.release"));
    std::fs::write(dir.join(format!("{gate}.parked")), b"")?;
    std::thread::Builder::new()
        .name(format!("fault-gate-{gate}"))
        .spawn(move || {
            let read = loop {
                if release.is_closed() {
                    return;
                }
                match std::fs::read_to_string(&file) {
                    // A writer creates the file before it writes to it.
                    Ok(read) if !read.is_empty() => break read,
                    Ok(_) | Err(_) => std::thread::sleep(POLL),
                }
            };
            let _ = release.send(if read.trim() == "call" {
                Release::Call
            } else {
                Release::Error
            });
        })?;
    Ok(released)
}

/// Runs `call` as `fault` says.
async fn run<T, F: Future<Output = io::Result<T>>>(
    fault: Fault,
    call: impl FnOnce() -> F,
) -> io::Result<T> {
    match fault {
        Fault::Fail(error) => Err(error),
        Fault::FailAfter(error) => {
            call().await?;
            Err(error)
        }
        Fault::Gate(released, error) => match released.await {
            Ok(Release::Call) => call().await,
            Ok(Release::Error) | Err(_) => Err(error),
        },
        Fault::None => call().await,
    }
}

impl<S: KVStore + Send + Sync + 'static> KVStore for FaultyStore<S> {
    fn read(
        &self,
        primary_namespace: &str,
        secondary_namespace: &str,
        key: &str,
    ) -> impl Future<Output = Result<Vec<u8>, io::Error>> + 'static + Send {
        let fault = self.fault(Op::Read, primary_namespace, secondary_namespace, Some(key));
        let inner = Arc::clone(&self.inner);
        let (primary, secondary, key) = owned(primary_namespace, secondary_namespace, key);
        async move { run(fault, || inner.read(&primary, &secondary, &key)).await }
    }

    fn write(
        &self,
        primary_namespace: &str,
        secondary_namespace: &str,
        key: &str,
        buf: Vec<u8>,
    ) -> impl Future<Output = Result<(), io::Error>> + 'static + Send {
        let fault = self.fault(Op::Write, primary_namespace, secondary_namespace, Some(key));
        let inner = Arc::clone(&self.inner);
        let (primary, secondary, key) = owned(primary_namespace, secondary_namespace, key);
        async move { run(fault, || inner.write(&primary, &secondary, &key, buf)).await }
    }

    fn remove(
        &self,
        primary_namespace: &str,
        secondary_namespace: &str,
        key: &str,
        lazy: bool,
    ) -> impl Future<Output = Result<(), io::Error>> + 'static + Send {
        let fault = self.fault(
            Op::Remove,
            primary_namespace,
            secondary_namespace,
            Some(key),
        );
        let inner = Arc::clone(&self.inner);
        let (primary, secondary, key) = owned(primary_namespace, secondary_namespace, key);
        async move { run(fault, || inner.remove(&primary, &secondary, &key, lazy)).await }
    }

    fn list(
        &self,
        primary_namespace: &str,
        secondary_namespace: &str,
    ) -> impl Future<Output = Result<Vec<String>, io::Error>> + 'static + Send {
        let fault = self.fault(Op::List, primary_namespace, secondary_namespace, None);
        let inner = Arc::clone(&self.inner);
        let (primary, secondary, _) = owned(primary_namespace, secondary_namespace, "");
        async move { run(fault, || inner.list(&primary, &secondary)).await }
    }
}

impl<S: PaginatedKVStore + Send + Sync + 'static> PaginatedKVStore for FaultyStore<S> {
    fn list_paginated(
        &self,
        primary_namespace: &str,
        secondary_namespace: &str,
        page_token: Option<PageToken>,
    ) -> impl Future<Output = Result<PaginatedListResponse, io::Error>> + 'static + Send {
        let fault = self.fault(Op::List, primary_namespace, secondary_namespace, None);
        let inner = Arc::clone(&self.inner);
        let (primary, secondary, _) = owned(primary_namespace, secondary_namespace, "");
        async move {
            run(fault, || {
                inner.list_paginated(&primary, &secondary, page_token)
            })
            .await
        }
    }
}

impl<S: BatchKVStore + Send + Sync + 'static> BatchKVStore for FaultyStore<S> {
    fn write_batch(
        &self,
        ops: Vec<BatchOp>,
    ) -> impl Future<Output = Result<(), io::Error>> + 'static + Send {
        let fault = self.batch_fault(&ops);
        let inner = Arc::clone(&self.inner);
        async move { run(fault, || inner.write_batch(ops)).await }
    }
}

fn owned(primary: &str, secondary: &str, key: &str) -> (String, String, String) {
    (primary.to_string(), secondary.to_string(), key.to_string())
}

#[cfg(test)]
mod tests {
    use tender_ldk_engine::lightning::util::persist::{KVStoreSync, PaginatedKVStoreSyncWrapper};

    use super::*;
    use crate::kv::Memory;
    use crate::temp_data_dir::TempDataDir;

    fn rule(op: Op, key: Option<&str>, nth: usize, action: Action) -> Rule {
        Rule {
            op,
            primary: "payments".to_string(),
            secondary: String::new(),
            key: key.map(str::to_string),
            nth: NonZeroUsize::new(nth).unwrap(),
            action,
        }
    }

    type Store = FaultyStore<PaginatedKVStoreSyncWrapper<Arc<Memory>>>;

    fn store(memory: &Arc<Memory>, rules: Vec<Rule>, dir: Option<PathBuf>) -> Store {
        FaultyStore::new(PaginatedKVStoreSyncWrapper(Arc::clone(memory)), rules, dir).unwrap()
    }

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap()
    }

    #[test]
    fn a_plan_names_each_rules_call_ordinal_and_action() {
        assert_eq!(
            parse(" write payments//ab 2 fail; read outbound_tombstones//* 1 fail-after ;remove a/b/c 3 gate:r1;").unwrap(),
            [
                rule(Op::Write, Some("ab"), 2, Action::Fail),
                Rule {
                    primary: "outbound_tombstones".to_string(),
                    ..rule(Op::Read, None, 1, Action::FailAfter)
                },
                Rule {
                    primary: "a".to_string(),
                    secondary: "b".to_string(),
                    ..rule(Op::Remove, Some("c"), 3, Action::Gate("r1".to_string()))
                },
            ]
        );
        assert_eq!(parse("").unwrap(), []);
    }

    #[test]
    fn a_rule_that_cannot_be_read_is_refused_naming_it() {
        assert!(matches!(
            parse("write payments/ 1 fail"),
            Err(PlanError::Shape { rule }) if rule == "write payments/ 1 fail"
        ));
        assert!(matches!(
            parse("write payments//k 1"),
            Err(PlanError::Shape { .. })
        ));
        assert!(matches!(
            parse("touch payments//k 1 fail"),
            Err(PlanError::Op { op, .. }) if op == "touch"
        ));
        assert!(matches!(
            parse("write payments//k 0 fail"),
            Err(PlanError::Nth { nth, .. }) if nth == "0"
        ));
        assert!(matches!(
            parse("write payments//k 1 gate:"),
            Err(PlanError::Action { action, .. }) if action == "gate:"
        ));
        let memory = Arc::new(Memory::default());
        assert!(matches!(
            FaultyStore::new(
                PaginatedKVStoreSyncWrapper(memory),
                vec![rule(Op::Write, None, 1, Action::Gate("g".to_string()))],
                None
            ),
            Err(PlanError::NoDir { .. })
        ));
    }

    #[test]
    fn a_rule_fails_only_the_nth_call_it_picks() {
        let memory = Arc::new(Memory::default());
        let faulty = store(
            &memory,
            vec![rule(Op::Write, Some("k"), 2, Action::Fail)],
            None,
        );
        runtime().block_on(async {
            faulty
                .write("payments", "", "other", vec![0])
                .await
                .unwrap();
            faulty.write("payments", "", "k", vec![1]).await.unwrap();
            let failed = faulty
                .write("payments", "", "k", vec![2])
                .await
                .unwrap_err();
            assert_eq!(failed.kind(), io::ErrorKind::Other);
            assert!(
                failed
                    .to_string()
                    .contains("injected fault: write payments//k"),
                "{failed}"
            );
            faulty.write("payments", "", "k", vec![3]).await.unwrap();
        });
        assert_eq!(memory.read("payments", "", "k").unwrap(), [3]);
    }

    #[test]
    fn a_failed_after_call_reaches_the_store() {
        let memory = Arc::new(Memory::default());
        let faulty = store(
            &memory,
            vec![rule(Op::Write, None, 1, Action::FailAfter)],
            None,
        );
        let written = runtime().block_on(faulty.write("payments", "", "k", vec![1]));
        assert!(written.is_err());
        assert_eq!(memory.read("payments", "", "k").unwrap(), [1]);
    }

    #[test]
    fn a_gated_call_parks_until_its_release_lets_it_through_or_fails_it() {
        let dir = TempDataDir::new("faults-gate");
        std::fs::create_dir_all(dir.0.as_ref()).unwrap();
        let memory = Arc::new(Memory::default());
        let faulty = Arc::new(store(
            &memory,
            vec![
                rule(Op::Write, Some("through"), 1, Action::Gate("a".to_string())),
                rule(Op::Write, Some("failed"), 1, Action::Gate("b".to_string())),
            ],
            Some(dir.0.as_ref().to_path_buf()),
        ));
        let runtime = runtime();
        for (gate, key, release) in [("a", "through", "call"), ("b", "failed", "error")] {
            let held = Arc::clone(&faulty);
            let call = runtime.spawn(async move { held.write("payments", "", key, vec![1]).await });
            let parked = dir.0.file(&format!("{gate}.parked"));
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while !parked.exists() {
                assert!(std::time::Instant::now() < deadline, "{gate} never parked");
                std::thread::sleep(POLL);
            }
            assert!(!call.is_finished());
            assert!(memory.read("payments", "", key).is_err());
            std::fs::write(dir.0.file(&format!("{gate}.release")), release).unwrap();
            let written = runtime.block_on(call).unwrap();
            assert_eq!(written.is_ok(), release == "call", "{gate}: {written:?}");
            assert_eq!(memory.read("payments", "", key).is_ok(), release == "call");
        }
    }

    #[test]
    fn a_gate_waits_while_its_release_file_is_empty() {
        let dir = TempDataDir::new("faults-empty");
        std::fs::create_dir_all(dir.0.as_ref()).unwrap();
        let release = dir.0.file("empty.release");
        let made = std::process::Command::new("mkfifo")
            .arg(&release)
            .status()
            .unwrap();
        assert!(made.success(), "{made}");
        let memory = Arc::new(Memory::default());
        let faulty = store(
            &memory,
            vec![rule(Op::Write, None, 1, Action::Gate("empty".to_string()))],
            Some(dir.0.as_ref().to_path_buf()),
        );
        let runtime = runtime();
        let call = runtime.spawn(async move { faulty.write("payments", "", "k", vec![1]).await });
        // Opening a FIFO to write blocks until the gate opens it to read (fifo(7)).
        let empty = std::fs::OpenOptions::new()
            .write(true)
            .open(&release)
            .unwrap();
        let next = dir.0.file("empty.next");
        std::fs::write(&next, "call").unwrap();
        std::fs::rename(&next, &release).unwrap();
        // The gate's pending read now ends with nothing read.
        drop(empty);
        runtime.block_on(call).unwrap().unwrap();
        assert_eq!(memory.read("payments", "", "k").unwrap(), [1]);
    }

    /// The names of this process's threads, as Linux lists them.
    fn threads() -> Vec<String> {
        std::fs::read_dir("/proc/self/task")
            .unwrap()
            .filter_map(|task| std::fs::read_to_string(task.ok()?.path().join("comm")).ok())
            .map(|name| name.trim_end().to_string())
            .collect()
    }

    #[test]
    fn a_gated_call_dropped_before_its_release_stops_its_gates_thread() {
        let dir = TempDataDir::new("faults-dropped");
        std::fs::create_dir_all(dir.0.as_ref()).unwrap();
        let memory = Arc::new(Memory::default());
        let faulty = Arc::new(store(
            &memory,
            vec![rule(
                Op::Write,
                None,
                1,
                Action::Gate("dropped".to_string()),
            )],
            Some(dir.0.as_ref().to_path_buf()),
        ));
        let runtime = runtime();
        let call = runtime.spawn(async move { faulty.write("payments", "", "k", vec![1]).await });
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !dir.0.file("dropped.parked").exists() {
            assert!(std::time::Instant::now() < deadline, "never parked");
            std::thread::sleep(POLL);
        }
        assert!(threads().contains(&"fault-gate-drop".to_string()));
        call.abort();
        assert!(runtime.block_on(call).unwrap_err().is_cancelled());
        while threads().contains(&"fault-gate-drop".to_string()) {
            assert!(
                std::time::Instant::now() < deadline,
                "the gate's thread outlived its call"
            );
            std::thread::sleep(POLL);
        }
        assert!(memory.read("payments", "", "k").is_err());
    }

    #[test]
    fn write_batch_fail_skips_entire_batch() {
        let memory = Arc::new(Memory::default());
        let faulty = store(
            &memory,
            vec![rule(Op::Write, Some("b"), 1, Action::Fail)],
            None,
        );
        let res = runtime().block_on(faulty.write_batch(vec![
            BatchOp::Put {
                primary_namespace: "payments".to_string(),
                secondary_namespace: String::new(),
                key: "a".to_string(),
                buf: vec![1],
            },
            BatchOp::Put {
                primary_namespace: "payments".to_string(),
                secondary_namespace: String::new(),
                key: "b".to_string(),
                buf: vec![2],
            },
        ]));
        assert!(res.is_err());
        assert!(memory.read("payments", "", "a").is_err());
        assert!(memory.read("payments", "", "b").is_err());
    }

    #[test]
    fn write_batch_fail_after_commits_entire_batch_and_stops_rule_counting() {
        let memory = Arc::new(Memory::default());
        let faulty = store(
            &memory,
            vec![
                rule(Op::Write, Some("a"), 1, Action::FailAfter),
                rule(Op::Write, Some("b"), 1, Action::Fail),
            ],
            None,
        );
        runtime().block_on(async {
            let err = faulty
                .write_batch(vec![
                    BatchOp::Put {
                        primary_namespace: "payments".to_string(),
                        secondary_namespace: String::new(),
                        key: "a".to_string(),
                        buf: vec![1],
                    },
                    BatchOp::Put {
                        primary_namespace: "payments".to_string(),
                        secondary_namespace: String::new(),
                        key: "b".to_string(),
                        buf: vec![2],
                    },
                ])
                .await
                .unwrap_err();
            assert!(err.to_string().contains("write payments//a"), "{err}");
            assert_eq!(memory.read("payments", "", "a").unwrap(), [1]);
            assert_eq!(memory.read("payments", "", "b").unwrap(), [2]);
            // Op "b" in the batch was uncounted after "a" fired, so the next write to "b" fires.
            let next_err = faulty
                .write("payments", "", "b", vec![3])
                .await
                .unwrap_err();
            assert!(
                next_err.to_string().contains("write payments//b"),
                "{next_err}"
            );
        });
    }

    #[test]
    fn write_batch_gate_parks_once_for_first_firing_rule() {
        let dir = TempDataDir::new("faults-batch-gate");
        std::fs::create_dir_all(dir.0.as_ref()).unwrap();
        let memory = Arc::new(Memory::default());
        let faulty = Arc::new(store(
            &memory,
            vec![
                rule(Op::Write, Some("a"), 1, Action::Gate("g1".to_string())),
                rule(Op::Write, Some("b"), 1, Action::Gate("g2".to_string())),
            ],
            Some(dir.0.as_ref().to_path_buf()),
        ));
        let runtime = runtime();
        let held = Arc::clone(&faulty);
        let call = runtime.spawn(async move {
            held.write_batch(vec![
                BatchOp::Put {
                    primary_namespace: "payments".to_string(),
                    secondary_namespace: String::new(),
                    key: "a".to_string(),
                    buf: vec![1],
                },
                BatchOp::Put {
                    primary_namespace: "payments".to_string(),
                    secondary_namespace: String::new(),
                    key: "b".to_string(),
                    buf: vec![2],
                },
            ])
            .await
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !dir.0.file("g1.parked").exists() {
            assert!(std::time::Instant::now() < deadline, "g1 never parked");
            std::thread::sleep(POLL);
        }
        assert!(!dir.0.file("g2.parked").exists());
        assert!(memory.read("payments", "", "a").is_err());
        assert!(memory.read("payments", "", "b").is_err());
        std::fs::write(dir.0.file("g1.release"), "call").unwrap();
        runtime.block_on(call).unwrap().unwrap();
        assert!(!dir.0.file("g2.parked").exists());
        assert_eq!(memory.read("payments", "", "a").unwrap(), [1]);
        assert_eq!(memory.read("payments", "", "b").unwrap(), [2]);
    }
}
