use super::*;
use crate::manager::cgroup::{
    check_oom_score_adj, format_i16, CgroupMode, CgroupRequest, RunCgroup,
};

fn cgroup_request(path: &str, mode: CgroupMode) -> CgroupRequest {
    CgroupRequest {
        path: path.to_owned(),
        mode,
        margin: None,
        memory_max: None,
    }
}

fn new_error(req: &CgroupRequest) -> String {
    format!("{:#}", RunCgroup::new(req, 1 << 30, 1 << 30).err().unwrap())
}

#[test]
fn oom_score_adj_formats_without_allocating() {
    for value in [-1000i16, -500, -1, 0, 7, 1000, i16::MIN, i16::MAX] {
        let mut buf = [0u8; 8];
        assert_eq!(format_i16(value, &mut buf), value.to_string().as_bytes());
    }
}

#[test]
fn a_cgroup_request_is_validated_before_touching_the_filesystem() {
    let relative = cgroup_request("genvm/duty", CgroupMode::AsIs);
    assert!(new_error(&relative).contains("must be absolute"));

    let mut margin_as_is = cgroup_request("/nonexistent", CgroupMode::AsIs);
    margin_as_is.margin = Some("2".parse().unwrap());
    assert!(new_error(&margin_as_is).contains("require mode leaf"));

    let mut exact_as_is = cgroup_request("/nonexistent", CgroupMode::AsIs);
    exact_as_is.memory_max = Some(1 << 30);
    assert!(new_error(&exact_as_is).contains("require mode leaf"));

    let mut both = cgroup_request("/nonexistent", CgroupMode::Leaf);
    both.margin = Some("2".parse().unwrap());
    both.memory_max = Some(1 << 30);
    assert!(new_error(&both).contains("are exclusive"));
}

#[cfg(target_os = "linux")]
#[test]
fn oom_score_adj_excludes_unkillable() {
    for adj in [-999, 0, 1000] {
        check_oom_score_adj(adj).unwrap();
    }
    for adj in [-1000, 1001, i16::MIN] {
        let error = check_oom_score_adj(adj).unwrap_err().to_string();
        assert!(error.contains("-999..=1000"), "{error}");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_cgroup_must_be_on_cgroup2() {
    let not_cgroup = cgroup_request(std::env::temp_dir().to_str().unwrap(), CgroupMode::AsIs);
    assert!(new_error(&not_cgroup).contains("not on a cgroup v2 filesystem"));
}

/// Stands in for an executor: reports where it runs, then holds or allocates
#[cfg(target_os = "linux")]
#[test]
fn executor_fixture() {
    let Some(mode) = std::env::var_os("GENVM_TEST_EXECUTOR_CGROUP_MODE") else {
        return;
    };
    let mode = mode.into_string().unwrap();
    let dir = std::path::PathBuf::from(std::env::var_os("GENVM_TEST_EXECUTOR_CGROUP_DIR").unwrap());
    std::io::copy(&mut std::io::stdin().lock(), &mut std::io::sink()).unwrap();

    std::fs::copy(
        "/proc/self/cgroup",
        dir.join(&mode).with_extension("cgroup"),
    )
    .unwrap();
    std::fs::copy(
        "/proc/self/oom_score_adj",
        dir.join(&mode).with_extension("adj"),
    )
    .unwrap();
    if mode == "runaway" {
        let mut memory = Vec::<u8>::new();
        loop {
            memory.extend(std::iter::repeat_n(1u8, 1 << 20));
            std::hint::black_box(&memory);
        }
    }
    let release =
        std::os::unix::net::UnixListener::bind(dir.join(&mode).with_extension("done")).unwrap();
    std::fs::write(dir.join(&mode).with_extension("ready"), b"").unwrap();
    release.accept().unwrap();
}

#[cfg(target_os = "linux")]
struct Fixture {
    app: sync::DArc<crate::manager::AppContext>,
    dir: std::path::PathBuf,
}

#[cfg(target_os = "linux")]
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[cfg(target_os = "linux")]
impl Fixture {
    async fn new() -> Self {
        use std::os::unix::fs::PermissionsExt;

        let dir =
            std::env::temp_dir().join(format!("genvm-cgroup-test-{}", rand::random::<u128>()));
        let runner = dir.join("v0.4.0/bin/genvm");
        std::fs::create_dir_all(runner.parent().unwrap()).unwrap();
        let quote = |value: &std::path::Path| {
            format!("'{}'", value.display().to_string().replace('\'', "'\\''"))
        };
        std::fs::write(
            &runner,
            format!(
                "#!/bin/sh\nfor arg; do\n  case \"$arg\" in\n    --fixture=*) export GENVM_TEST_EXECUTOR_CGROUP_MODE=\"${{arg#*=}}\" ;;\n  esac\ndone\nexport GENVM_TEST_EXECUTOR_CGROUP_DIR={}\nexec {} --exact manager::run::tests::cgroups::executor_fixture\n",
                quote(&dir),
                quote(&std::env::current_exe().unwrap()),
            ),
        )
        .unwrap();
        std::fs::set_permissions(&runner, std::fs::Permissions::from_mode(0o700)).unwrap();

        let mut run_ctx = test_ctx("5m", 3);
        run_ctx.executors_path = dir.clone();
        let app = test_app_ctx_with_manifest(
            "dev".into(),
            "runner_forks: []\nexecutor_versions:\n  v0.4.0:\n    fork: genvm/executor/v0.4\n",
            run_ctx,
        )
        .await;
        Self { app, dir }
    }

    fn start(&self, mode: &str, cgroup: CgroupRequest) -> GenVMId {
        self.start_with(mode, Some(cgroup), None)
    }

    fn start_with(
        &self,
        mode: &str,
        cgroup: Option<CgroupRequest>,
        oom_score_adj: Option<i16>,
    ) -> GenVMId {
        let mut request = module_request();
        request.no_modules = true;
        request.is_sync = true;
        request.debug_mode = genvm_common::DebugMode::Safe;
        request.extra_args = vec![format!("--fixture={mode}")];
        request.cgroup = cgroup;
        request.oom_score_adj = oom_score_adj;
        self.app.run_ctx.start(self.app.clone(), request)
    }

    fn report(&self, mode: &str, kind: &str) -> String {
        std::fs::read_to_string(self.dir.join(mode).with_extension(kind)).unwrap()
    }

    async fn wait_ready(&self, mode: &str, id: GenVMId) {
        let ctx = &self.app.run_ctx;
        let (_, events) = ctx.attach(ctx.boot_id(), id).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while !self.dir.join(mode).with_extension("ready").exists() {
                if let Snapshot::Event(event) = &*events.borrow() {
                    assert!(
                        !event.is_terminal(),
                        "fixture {mode} ended early: {event:?}"
                    );
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("fixture {mode} did not become ready"));
    }

    async fn release(&self, mode: &str, id: GenVMId) -> Event {
        std::os::unix::net::UnixStream::connect(self.dir.join(mode).with_extension("done"))
            .unwrap();
        self.terminal(id).await
    }

    async fn terminal(&self, id: GenVMId) -> Event {
        let ctx = &self.app.run_ctx;
        let (mut snapshot, mut events) = ctx.attach(ctx.boot_id(), id).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(20), async {
            loop {
                if let Snapshot::Event(event) = snapshot {
                    if event.is_terminal() {
                        return event;
                    }
                }
                events.changed().await.unwrap();
                snapshot = events.borrow_and_update().clone();
            }
        })
        .await
        .unwrap_or_else(|_| panic!("run {} had no terminal event", id.0))
    }
}

/// A fresh child of `GENVM_TEST_CGROUP_ROOT`, a delegated cgroup v2 directory with no processes of
/// its own and `+memory` for its children, so tests running in parallel never see each other's leaves
#[cfg(target_os = "linux")]
struct ScratchCgroup(std::path::PathBuf);

#[cfg(target_os = "linux")]
impl std::ops::Deref for ScratchCgroup {
    type Target = std::path::Path;

    fn deref(&self) -> &std::path::Path {
        &self.0
    }
}

#[cfg(target_os = "linux")]
impl Drop for ScratchCgroup {
    fn drop(&mut self) {
        let removed = std::fs::remove_dir(&self.0);
        if !std::thread::panicking() {
            removed.unwrap();
        }
    }
}

#[cfg(target_os = "linux")]
fn delegated_root() -> ScratchCgroup {
    let root = std::path::PathBuf::from(
        std::env::var_os("GENVM_TEST_CGROUP_ROOT").expect("GENVM_TEST_CGROUP_ROOT"),
    );
    let scratch = ScratchCgroup(root.join(format!("test-{:016x}", rand::random::<u64>())));
    std::fs::create_dir(&scratch.0).unwrap();
    std::fs::write(scratch.join("cgroup.subtree_control"), "+memory").unwrap();
    scratch
}

#[cfg(target_os = "linux")]
fn child_dirs(path: &std::path::Path) -> Vec<std::path::PathBuf> {
    std::fs::read_dir(path)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.is_dir())
        .collect()
}

#[cfg(target_os = "linux")]
fn read_trimmed(path: std::path::PathBuf) -> String {
    std::fs::read_to_string(path).unwrap().trim().to_owned()
}

#[cfg(target_os = "linux")]
fn assert_in_cgroup(report: &str, path: &std::path::Path) {
    let relative = path.strip_prefix("/sys/fs/cgroup").unwrap();
    assert_eq!(report.trim(), format!("0::/{}", relative.display()));
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "requires GENVM_TEST_CGROUP_ROOT, a delegated cgroup v2 directory with +memory for children"]
async fn a_leaf_is_sized_scored_and_removed() {
    let root = delegated_root();
    let fixture = Fixture::new().await;
    let mut cgroup = cgroup_request(root.to_str().unwrap(), CgroupMode::Leaf);
    cgroup.margin = Some("3/2".parse().unwrap());

    let id = fixture.start_with("hold", Some(cgroup), Some(700));
    fixture.wait_ready("hold", id).await;
    let leaves = child_dirs(&root);
    assert_eq!(leaves.len(), 1, "{leaves:?}");
    let leaf = &leaves[0];
    assert_in_cgroup(&fixture.report("hold", "cgroup"), leaf);
    assert_eq!(fixture.report("hold", "adj").trim(), "700");
    assert_eq!(read_trimmed(leaf.join("memory.oom.group")), "1");
    // (1 permit + 1 GiB overhead) × 3/2
    assert_eq!(
        read_trimmed(leaf.join("memory.max")),
        (3u64 << 30).to_string()
    );
    assert_eq!(fixture.app.run_ctx.get_current_permits(), 2);

    let event = fixture.release("hold", id).await;
    assert!(
        matches!(
            event,
            Event::Finished {
                reason: None,
                exit_code: Some(0),
                memory_peak_bytes: Some(peak),
                ..
            } if peak > 0
        ),
        "{event:?}"
    );
    assert!(
        child_dirs(&root).is_empty(),
        "a reaped run's leaf must be removed"
    );
    assert_eq!(fixture.app.run_ctx.get_current_permits(), 3);
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "requires GENVM_TEST_CGROUP_ROOT, a delegated cgroup v2 directory with +memory for children"]
async fn a_leaf_oom_kills_and_reports_the_run() {
    let root = delegated_root();
    // With swap the runaway would page out instead of being killed
    std::fs::write(root.join("memory.swap.max"), "0").unwrap();
    let mut by_margin = cgroup_request(root.to_str().unwrap(), CgroupMode::Leaf);
    // (1 permit + 1 GiB overhead) / 32 = 64 MiB
    by_margin.margin = Some("1/32".parse().unwrap());
    let mut exact = cgroup_request(root.to_str().unwrap(), CgroupMode::Leaf);
    exact.memory_max = Some(64 << 20);

    for cgroup in [exact, by_margin] {
        let fixture = Fixture::new().await;
        let id = fixture.start("runaway", cgroup);
        let event = fixture.terminal(id).await;
        assert!(
            matches!(
                event,
                Event::Finished {
                    reason: Some("cgroup_oom_kill"),
                    exit_code: None,
                    consumed_result: None,
                    memory_peak_bytes: Some(peak),
                    ..
                } if peak > 0 && peak <= 64 << 20
            ),
            "{event:?}"
        );
        assert!(child_dirs(&root).is_empty());
        assert_eq!(fixture.app.run_ctx.get_current_permits(), 3);
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "requires GENVM_TEST_CGROUP_ROOT, a delegated cgroup v2 directory with +memory for children"]
async fn as_is_shares_the_cgroup_and_reports_nothing() {
    let root = delegated_root();
    let tier = root.join(format!("tier-{}", rand::random::<u64>()));
    std::fs::create_dir(&tier).unwrap();
    let _tier = sync::DropGuard::new(|| std::fs::remove_dir(&tier).unwrap());
    let fixture = Fixture::new().await;

    let first = fixture.start(
        "first",
        cgroup_request(tier.to_str().unwrap(), CgroupMode::AsIs),
    );
    let second = fixture.start(
        "second",
        cgroup_request(tier.to_str().unwrap(), CgroupMode::AsIs),
    );
    for (mode, id) in [("first", first), ("second", second)] {
        fixture.wait_ready(mode, id).await;
        assert_in_cgroup(&fixture.report(mode, "cgroup"), &tier);
    }
    assert!(child_dirs(&tier).is_empty(), "as_is must not create a leaf");

    for (mode, id) in [("first", first), ("second", second)] {
        let event = fixture.release(mode, id).await;
        assert!(
            matches!(
                event,
                Event::Finished {
                    reason: None,
                    memory_peak_bytes: None,
                    exit_code: Some(0),
                    ..
                }
            ),
            "{event:?}"
        );
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "requires GENVM_TEST_CGROUP_ROOT, a delegated cgroup v2 directory with +memory for children"]
async fn a_cgroup_that_cannot_be_honored_fails_the_run() {
    use std::os::unix::fs::PermissionsExt;

    // Root bypasses both the file mode and the score minimum exercised here
    if unsafe { libc::geteuid() } == 0 {
        return;
    }
    let root = delegated_root();
    let fixture = Fixture::new().await;
    let failed_to_start = |event: Event, expected: &str| match event {
        Event::FailedToStart { error, .. } => assert!(error.contains(expected), "{error}"),
        event => panic!("expected failed_to_start with {expected:?}: {event:?}"),
    };

    // A leaf needs the memory controller enabled for the children of its parent
    let bare = root.join(format!("bare-{}", rand::random::<u64>()));
    std::fs::create_dir(&bare).unwrap();
    let _bare = sync::DropGuard::new(|| std::fs::remove_dir(&bare).unwrap());
    let id = fixture.start(
        "bare",
        cgroup_request(bare.to_str().unwrap(), CgroupMode::Leaf),
    );
    failed_to_start(
        fixture.terminal(id).await,
        "does not enable the memory controller",
    );

    // A cgroup the manager cannot write to is refused before spawn
    let locked = root.join(format!("locked-{}", rand::random::<u64>()));
    std::fs::create_dir(&locked).unwrap();
    let _locked = sync::DropGuard::new(|| std::fs::remove_dir(&locked).unwrap());
    let procs = locked.join("cgroup.procs");
    std::fs::set_permissions(&procs, std::fs::Permissions::from_mode(0o444)).unwrap();
    let id = fixture.start(
        "locked",
        cgroup_request(locked.to_str().unwrap(), CgroupMode::AsIs),
    );
    failed_to_start(fixture.terminal(id).await, "cgroup.procs");

    let missing = root.join("missing");
    let id = fixture.start(
        "missing",
        cgroup_request(missing.to_str().unwrap(), CgroupMode::AsIs),
    );
    failed_to_start(fixture.terminal(id).await, "opening");

    // An unprivileged process cannot go below its inherited minimum
    let id = fixture.start_with(
        "lowered",
        Some(cgroup_request(root.to_str().unwrap(), CgroupMode::Leaf)),
        Some(-999),
    );
    failed_to_start(fixture.terminal(id).await, "spawning executor");
    assert!(child_dirs(&root).iter().all(|dir| !dir
        .file_name()
        .unwrap()
        .to_str()
        .unwrap()
        .starts_with("genvm-run-")));
    assert_eq!(fixture.app.run_ctx.get_current_permits(), 3);
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires GENVM_TEST_CGROUP_ROOT, a delegated cgroup v2 directory with +memory for children"]
fn an_exact_leaf_is_ceiled_to_a_page_and_never_grows() {
    let root = delegated_root();
    let mut req = cgroup_request(root.to_str().unwrap(), CgroupMode::Leaf);
    req.memory_max = Some((64 << 20) + 1);
    let cgroup = RunCgroup::new(&req, 4 << 30, 1 << 30).unwrap();
    let leaf = child_dirs(&root).pop().unwrap();
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as u64;
    let expected = ((64 << 20) + page).to_string();
    assert_eq!(read_trimmed(leaf.join("memory.max")), expected);

    let _child = cgroup.reserve_child().unwrap();
    assert_eq!(read_trimmed(leaf.join("memory.max")), expected);
    drop(_child);
    drop(cgroup);

    req.memory_max = Some(0);
    let error = format!(
        "{:#}",
        RunCgroup::new(&req, 4 << 30, 1 << 30).err().unwrap()
    );
    assert!(error.contains("must be positive"), "{error}");
    assert!(child_dirs(&root).is_empty());
}

/// Raising a score needs no privilege and no cgroup
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_score_applies_without_a_cgroup() {
    let fixture = Fixture::new().await;
    let id = fixture.start_with("scored", None, Some(1000));
    fixture.wait_ready("scored", id).await;
    assert_eq!(fixture.report("scored", "adj").trim(), "1000");
    let event = fixture.release("scored", id).await;
    assert!(
        matches!(
            event,
            Event::Finished {
                reason: None,
                memory_peak_bytes: None,
                exit_code: Some(0),
                ..
            }
        ),
        "{event:?}"
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn an_unkillable_score_fails_the_run() {
    let fixture = Fixture::new().await;
    let id = fixture.start_with("unkillable", None, Some(-1000));
    match fixture.terminal(id).await {
        Event::FailedToStart { error, .. } => assert!(error.contains("-999..=1000"), "{error}"),
        event => panic!("expected failed_to_start: {event:?}"),
    }
    assert_eq!(fixture.app.run_ctx.get_current_permits(), 3);
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires GENVM_TEST_CGROUP_ROOT, a delegated cgroup v2 directory with +memory for children"]
fn a_leaf_grows_once_per_concurrent_child() {
    let root = delegated_root();
    let mut req = cgroup_request(root.to_str().unwrap(), CgroupMode::Leaf);
    req.margin = Some("2".parse().unwrap());
    let cgroup = RunCgroup::new(&req, 4 << 20, 1 << 20).unwrap();
    let leaf = child_dirs(&root).pop().unwrap();
    let max = || {
        read_trimmed(leaf.join("memory.max"))
            .parse::<u64>()
            .unwrap()
    };
    assert_eq!(max(), 10 << 20);

    let first = cgroup.reserve_child().unwrap();
    assert_eq!(max(), 12 << 20);
    let second = cgroup.reserve_child().unwrap();
    assert_eq!(max(), 14 << 20);
    drop(second);
    drop(first);
    // Sequential children reuse the room the deepest chain needed
    let _third = cgroup.reserve_child().unwrap();
    assert_eq!(max(), 14 << 20);
    drop(_third);
    drop(cgroup);
    assert!(!leaf.exists());
}
