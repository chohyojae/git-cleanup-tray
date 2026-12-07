// SPDX-License-Identifier: GPL-3.0-only

//! 사용자가 확인 창에서 고른 dirty worktree의 Force Update를 실제 임시 저장소로 검증한다 (PLAN 8.6).
//!
//! 고른 worktree만 변경을 버리고 fast-forward해야 한다. ignored 파일과 로컬 commit은 남아야 하고,
//! 확인을 기다리는 사이 상태가 바뀌었거나 진행 중인 Git 작업이 있으면 아무것도 버리지 않아야 한다.
//! 사용자가 고르지 않는 주기 실행은 dirty worktree를 건드리지 않는다.

mod common;

use std::path::{Path, PathBuf};

use common::{Sandbox, path_str};
use git_cleanup_tray::app::maintenance::{self, MaintenanceMode};
use git_cleanup_tray::app::selection;
use git_cleanup_tray::app::tasks::{ForceUpdate, PendingCleanup, ScanScope};
use git_cleanup_tray::git::repository::RepositoryId;
use git_cleanup_tray::git::sync::{self, DirtyWorktree, SyncResult};
use git_cleanup_tray::jobs::cancellation::CancellationToken;
use git_cleanup_tray::storage::repository_store::{self, RepositoryConfig};

/// 원격에 새 commit이 있고 작업 저장소에는 아직 fetch되지 않은 상태.
struct Fixture {
    /// 격리된 임시 저장소들.
    sandbox: Sandbox,
    /// 갱신 대상 작업 저장소 (main worktree).
    work: PathBuf,
    /// 원격 변경을 만드는 저장소.
    seed: PathBuf,
}

impl Fixture {
    /// base 이름을 추측하지 않도록 `trunk`를 쓰고, 경로에 공백과 한글을 넣는다.
    fn new() -> Self {
        let sandbox = Sandbox::new();
        let work = sandbox.clone_with_default("trunk", "강제 최신화 작업");
        let seed = sandbox.root.join("seed 강제 최신화 작업");
        let origin = sandbox.root.join("origin 강제 최신화 작업.git");
        sandbox.git(&seed, &["remote", "add", "origin", path_str(&origin)]);
        Self {
            sandbox,
            work,
            seed,
        }
    }

    /// 원격 trunk를 한 commit 진행시킨다.
    fn advance(&self) {
        self.sandbox.commit(&self.seed, "remote advances");
        self.sandbox
            .git(&self.seed, &["push", "-q", "origin", "trunk"]);
    }

    /// 실제 runner로 일반 최신화를 실행한다.
    fn sync(&self) -> SyncResult {
        sync::synchronize(&common::test_runner(), &self.work, "origin", &|| false)
            .expect("synchronize")
    }

    /// 실제 runner로 Force Update를 실행한다.
    fn force(&self, candidate: &DirtyWorktree) -> Option<&'static str> {
        sync::force_update(&common::test_runner(), &self.work, candidate).expect("force update")
    }

    /// 원격 trunk를 추적하는 linked worktree를 만든다.
    fn tracking_worktree(&self, name: &str, branch: &str) -> PathBuf {
        let path = self.sandbox.root.join(name);
        self.sandbox.git(
            &self.work,
            &[
                "worktree",
                "add",
                "-q",
                "--track",
                "-b",
                branch,
                path_str(&path),
                "origin/trunk",
            ],
        );
        path
    }
}

/// 추적 파일 수정, staged 새 파일, untracked 파일, ignored 파일을 만든다.
fn make_dirty(sandbox: &Sandbox, repo: &Path) {
    std::fs::write(repo.join("history.txt"), "로컬 수정\n").expect("modify tracked file");
    std::fs::write(repo.join("staged 파일.txt"), "staged").expect("staged file");
    sandbox.git(repo, &["add", "staged 파일.txt"]);
    std::fs::write(repo.join("untracked 파일.txt"), "untracked").expect("untracked file");
    std::fs::create_dir_all(repo.join("빌드 산출물")).expect("ignored dir");
    std::fs::write(repo.join("빌드 산출물").join("결과.bin"), "ignored").expect("ignored file");
    let exclude = sandbox.git(repo, &["rev-parse", "--git-path", "info/exclude"]);
    let exclude = repo.join(exclude.trim());
    std::fs::create_dir_all(exclude.parent().expect("info dir")).expect("create info dir");
    std::fs::write(&exclude, "빌드 산출물/\n").expect("write exclude");
}

/// `git status --porcelain` 출력. ignored 파일은 나오지 않는다.
fn status(sandbox: &Sandbox, repo: &Path) -> String {
    sandbox.git(repo, &["status", "--porcelain"])
}

/// 일반 최신화는 dirty main worktree를 건너뛰고 후보로 돌려주며, Force Update는 고른 worktree의
/// 변경만 버리고 fast-forward한다. ignored 파일은 남는다.
#[test]
fn force_update_discards_changes_and_keeps_ignored_files() {
    let f = Fixture::new();
    make_dirty(&f.sandbox, &f.work);
    f.advance();

    let result = f.sync();
    assert!(result.errors.is_empty(), "{:?}", result.errors);
    assert_eq!(result.updated, 0);
    assert_eq!(result.dirty.len(), 1, "{result:?}");
    let candidate = &result.dirty[0];
    assert!(candidate.is_main);
    assert_eq!(candidate.branch_name(), "trunk");
    assert!(
        result
            .skipped
            .iter()
            .any(|line| line.contains("uncommitted")),
        "{:?}",
        result.skipped
    );
    // 후보로 돌려준 것만으로는 아무것도 바뀌지 않는다.
    assert!(f.work.join("untracked 파일.txt").exists());

    assert_eq!(f.force(candidate), None);
    assert_eq!(
        f.sandbox.oid(&f.work, "HEAD"),
        f.sandbox.oid(&f.seed, "HEAD")
    );
    assert_eq!(status(&f.sandbox, &f.work), "");
    assert!(!f.work.join("untracked 파일.txt").exists());
    assert!(!f.work.join("staged 파일.txt").exists());
    assert!(f.work.join("빌드 산출물").join("결과.bin").exists());
    assert_eq!(
        std::fs::read(f.work.join("history.txt")).expect("read"),
        std::fs::read(f.seed.join("history.txt")).expect("read")
    );
}

/// linked worktree도 후보가 되고, 확인 뒤 branch가 바뀌었으면 아무것도 버리지 않는다.
#[test]
fn force_update_refuses_when_state_changed_after_the_check() {
    let f = Fixture::new();
    let tree = f.tracking_worktree("연결 작업 트리", "기능/작업");
    f.advance();
    std::fs::write(tree.join("history.txt"), "작업 중\n").expect("dirty");

    let result = f.sync();
    let candidate = result
        .dirty
        .iter()
        .find(|candidate| candidate.branch_name() == "기능/작업")
        .expect("linked worktree candidate")
        .clone();
    assert!(!candidate.is_main);
    assert_eq!(candidate.path, PathBuf::from(&tree));

    // 확인을 기다리는 사이 사용자가 commit했다.
    std::fs::write(tree.join("새 파일.txt"), "commit").expect("new file");
    f.sandbox.git(&tree, &["add", "새 파일.txt"]);
    f.sandbox.git(&tree, &["commit", "-q", "-m", "local"]);
    let head = f.sandbox.oid(&tree, "HEAD");

    assert_eq!(f.force(&candidate), Some("branch changed after the check"));
    assert_eq!(f.sandbox.oid(&tree, "HEAD"), head);
    assert_eq!(
        std::fs::read_to_string(tree.join("history.txt")).expect("read"),
        "작업 중\n"
    );
}

/// 진행 중인 merge, push하지 않은 로컬 commit, 잠긴 worktree는 Force Update 후보로 넘기지 않는다.
#[test]
fn unsafe_worktrees_are_not_offered() {
    let f = Fixture::new();
    let locked = f.tracking_worktree("잠긴 작업 트리", "잠김");
    f.sandbox
        .git(&f.work, &["worktree", "lock", path_str(&locked)]);
    std::fs::write(locked.join("history.txt"), "잠김\n").expect("dirty locked");

    let ahead = f.tracking_worktree("앞선 작업 트리", "앞섬");
    f.sandbox.commit(&ahead, "local only");
    std::fs::write(ahead.join("history.txt"), "앞섬\n").expect("dirty ahead");

    let merging = f.tracking_worktree("병합 중 작업 트리", "병합중");
    std::fs::write(merging.join("history.txt"), "병합 중\n").expect("dirty merging");
    let git_dir = f
        .sandbox
        .git(&merging, &["rev-parse", "--absolute-git-dir"]);
    let head = f.sandbox.oid(&merging, "HEAD");
    std::fs::write(
        Path::new(git_dir.trim()).join("MERGE_HEAD"),
        format!("{}\n", head.as_str()),
    )
    .expect("fake merge in progress");

    f.advance();
    let result = f.sync();
    assert!(
        result.dirty.is_empty(),
        "unsafe worktrees must not be offered: {:?}",
        result.dirty
    );
    for (name, reason) in [
        ("잠김", "locked"),
        ("앞섬", "ahead or diverged"),
        ("병합중", "another Git operation"),
    ] {
        assert!(
            result
                .skipped
                .iter()
                .any(|line| line.contains(name) && line.contains(reason)),
            "{name}: {:?}",
            result.skipped
        );
    }
}

/// 임시 저장소를 앱 등록 목록 형식으로 만든다.
fn config(path: &Path) -> RepositoryConfig {
    RepositoryConfig {
        id: RepositoryId(1),
        name: String::from("강제 최신화 저장소"),
        path: path.to_path_buf(),
        common_dir: path.join(".git"),
        enabled: true,
        remote_name: String::from("origin"),
        base_branch_override: None,
        custom_ref_namespaces: vec![String::from("refs/remote/")],
    }
}

/// 수동 Update와 Update & Clean은 dirty worktree를 확인 창 후보로만 돌려주고, 주기 실행은 아무것도
/// 버리지 않는다. 어느 쪽도 worker 안에서 변경을 버리지 않는다.
#[test]
fn maintenance_offers_dirty_worktrees_but_never_discards_them() {
    let f = Fixture::new();
    make_dirty(&f.sandbox, &f.work);
    f.sandbox.git(&f.work, &["branch", "merged"]);
    f.advance();
    let dir = f.sandbox.root.join("설정 폴더");
    repository_store::save(&dir, &[config(&f.work)]).expect("save repos");
    let before = f.sandbox.oid(&f.work, "HEAD");

    for mode in [
        MaintenanceMode::Update,
        MaintenanceMode::Review,
        MaintenanceMode::Clean,
    ] {
        let report = maintenance::run(
            &dir,
            ScanScope::Enabled,
            mode,
            &CancellationToken::new(),
            &mut |_| {},
        )
        .expect("run");
        assert_eq!(f.sandbox.oid(&f.work, "HEAD"), before, "{mode:?}");
        assert!(f.work.join("untracked 파일.txt").exists(), "{mode:?}");
        match mode {
            MaintenanceMode::Update => {
                let review = report.review.expect("update offers dirty worktrees");
                assert!(review.plans.is_empty());
                assert_eq!(review.updates.len(), 1);
                assert!(f.sandbox.ref_exists(&f.work, "refs/heads/merged"));
            }
            MaintenanceMode::Review => {
                let review = report.review.expect("review plan");
                assert_eq!(review.updates.len(), 1);
                assert_eq!(review.plans.len(), 1);
                assert_eq!(review.plans[0].branches.len(), 1);
                // 확인 전이므로 정리도 하지 않는다.
                assert!(report.cleanup.is_none());
                assert!(f.sandbox.ref_exists(&f.work, "refs/heads/merged"));
            }
            MaintenanceMode::Clean => {
                // 사용자가 고르지 않은 주기 실행은 Force Update 후보를 만들지도 쓰지도 않는다.
                assert!(report.review.is_none());
                assert!(report.cleanup.is_some());
                assert!(!f.sandbox.ref_exists(&f.work, "refs/heads/merged"));
            }
        }
    }
}

/// Force Update 줄은 체크하지 않은 상태로 마지막에 나오고, 체크한 것만 계획에 남는다.
#[test]
fn selection_lists_force_updates_unchecked_and_keeps_only_checked_ones() {
    let f = Fixture::new();
    make_dirty(&f.sandbox, &f.work);
    f.advance();
    let result = f.sync();
    let update = ForceUpdate {
        repository_id: RepositoryId(1),
        repository_path: f.work.clone(),
        worktree: result.dirty[0].clone(),
    };
    let mut pending = PendingCleanup {
        plans: Vec::new(),
        names: vec![(RepositoryId(1), String::from("강제 최신화 저장소"))],
        git_executable: None,
        updates: vec![update.clone(), update],
    };

    let items = selection::items(&pending);
    assert_eq!(items.len(), selection::selectable_count(&pending));
    assert_eq!(items.len(), 2);
    assert!(items.iter().all(|item| item.risky && !item.checked));
    assert_eq!(items[0].title, "Discard changes and update: trunk");
    assert!(items[0].note.starts_with("강제 최신화 저장소"));
    assert!(items[0].note.contains("main worktree"));
    assert_eq!(selection::selectable_dirty_count(&pending), 2);

    let none = selection::counts(&pending, &[false, false]);
    assert_eq!(none.actions(), 0);
    let one = selection::counts(&pending, &[false, true]);
    assert_eq!(one.updates, 1);
    assert_eq!(one.forced, 1);
    assert_eq!(one.repositories, 1);
    assert_eq!(one.actions(), 1);

    assert!(selection::apply(&mut pending, &[false, true]));
    assert_eq!(pending.updates.len(), 1);
    assert!(!selection::is_empty(&pending));
    assert!(selection::apply(&mut pending, &[false]));
    assert!(selection::is_empty(&pending));
}
