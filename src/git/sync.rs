// SPDX-License-Identifier: GPL-3.0-only

//! remote를 fetch하고 upstream이 있는 로컬 브랜치를 fast-forward로만 최신화한다.
//! 정리와 달리 깨끗한 main worktree도 갱신하지만, dirty/locked worktree는 변경하지 않는다.
//!
//! 커밋하지 않은 변경 때문에 갱신하지 못한 worktree는 [`DirtyWorktree`]로 돌려준다. 사용자가 확인
//! 창에서 직접 고른 것만 [`force_update`]가 변경을 버리고 갱신한다 (PLAN 8.6).

use std::collections::HashMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use crate::error::{CleanupError, Result};
use crate::git::guard::UserApprovedForce;
use crate::git::object::ObjectId;
use crate::git::read::TrackedBranch as Branch;
use crate::git::runner::{GitOutput, GitRunner};
use crate::git::{refs, repository, worktree};

/// 최신화 결과. fetch 자체의 실패는 이 값 대신 오류로 반환한다.
#[derive(Debug, Default)]
pub struct SyncResult {
    /// fast-forward한 로컬 브랜치 수.
    pub updated: usize,
    /// 안전 조건이나 upstream 설정 때문에 갱신하지 않은 브랜치와 이유.
    pub skipped: Vec<String>,
    /// 브랜치별 Git 실행 오류. 다른 브랜치는 계속 처리한다.
    pub errors: Vec<CleanupError>,
    /// 커밋하지 않은 변경 때문에 갱신하지 못한 worktree. `skipped`에도 같은 브랜치가 들어 있다.
    pub dirty: Vec<DirtyWorktree>,
}

/// 커밋하지 않은 변경이나 untracked 파일 때문에 fast-forward하지 못한 worktree.
///
/// 사용자가 확인 창에서 고르면 [`force_update`]가 변경을 버리고 `target`으로 갱신한다. 확인을 기다리는
/// 사이 상태가 바뀌었는지 비교하려고 확인 당시의 branch와 commit을 함께 들고 있다.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirtyWorktree {
    /// checkout된 로컬 브랜치의 full ref.
    pub branch: String,
    /// worktree 경로.
    pub path: PathBuf,
    /// main worktree면 `true`. 확인 창 문구에만 쓴다.
    pub is_main: bool,
    /// 확인 당시 브랜치 commit.
    pub head: ObjectId,
    /// fast-forward할 원격 추적 ref의 commit.
    pub target: ObjectId,
}

impl DirtyWorktree {
    /// `refs/heads/`를 뺀 브랜치 이름. 화면과 오류 문구에 쓴다.
    #[must_use]
    pub fn branch_name(&self) -> &str {
        self.branch
            .strip_prefix("refs/heads/")
            .unwrap_or(&self.branch)
    }
}

/// 브랜치 하나를 갱신한 결과.
enum BranchUpdate {
    /// fast-forward했다.
    Updated,
    /// 안전 조건 때문에 갱신하지 않았다.
    Skipped(&'static str),
    /// 커밋하지 않은 변경 때문에 갱신하지 않았다. 사용자가 고르면 강제로 갱신할 수 있다.
    Dirty(DirtyWorktree),
}

/// 커밋하지 않은 변경 때문에 건너뛸 때 `skipped`에 남기는 이유.
const DIRTY_REASON: &str = "worktree contains uncommitted or untracked changes";

/// remote를 fetch한 뒤, 해당 remote의 upstream을 추적하는 브랜치만 최신화한다.
///
/// 원격 추적 ref만 fetch하며 prune/tag 갱신은 하지 않는다. 로컬 변경을 버리거나 merge commit을
/// 만들지 않고, checkout하지 않은 브랜치는 Git의 fetch 검사로 checkout 경합까지 방어한다.
///
/// # Errors
///
/// 저장소나 remote 이름이 잘못되었거나 fetch/ref 조회에 실패하면 해당 오류.
pub fn synchronize<R: GitRunner + ?Sized>(
    runner: &R,
    path: &Path,
    remote: &str,
    cancelled: &dyn Fn() -> bool,
) -> Result<SyncResult> {
    if cancelled() {
        return Ok(SyncResult::default());
    }
    repository::identify(runner, path)?;
    let destination = format!("refs/remotes/{remote}/check");
    if remote.is_empty() || remote.starts_with('-') || remote == "." {
        return Err(CleanupError::RemoteNotFound(remote.to_owned()));
    }
    checked(
        runner,
        path,
        &["check-ref-format".as_ref(), destination.as_ref()],
    )?;
    checked(
        runner,
        path,
        &[
            "remote".as_ref(),
            "get-url".as_ref(),
            "--".as_ref(),
            remote.as_ref(),
        ],
    )?;
    let tracking_prefix = format!("refs/remotes/{remote}/");
    let tracking_head = format!("{tracking_prefix}HEAD");
    for entry in refs::list_refs(runner, path, &[&tracking_prefix], None)? {
        if entry.is_symbolic && entry.name != tracking_head {
            return Err(CleanupError::StateChanged(format!(
                "symbolic remote-tracking ref cannot be fetched safely: {}",
                entry.name,
            )));
        }
    }
    // 설정된 refspec/prune/mirror로 로컬 branch나 tag가 바뀌지 않도록 목적지를 제한한다.
    let refspec = format!("+refs/heads/*:refs/remotes/{remote}/*");
    checked(
        runner,
        path,
        &[
            "fetch".as_ref(),
            "--show-forced-updates".as_ref(),
            "--no-prune".as_ref(),
            "--no-prune-tags".as_ref(),
            "--no-tags".as_ref(),
            "--no-recurse-submodules".as_ref(),
            "--no-write-fetch-head".as_ref(),
            "--no-auto-maintenance".as_ref(),
            "--refmap=".as_ref(),
            "--".as_ref(),
            remote.as_ref(),
            refspec.as_ref(),
            // 일반적인 symbolic HEAD는 fetch 목적지에서 제외해 따라가 갱신하지 않는다.
            "^refs/heads/HEAD".as_ref(),
        ],
    )?;
    let branches = runner.open_read(path)?.tracked_branches()?;
    let targets: HashMap<_, _> = refs::list_refs(runner, path, &["refs/remotes/"], None)?
        .into_iter()
        .filter(|entry| entry.is_commit && !entry.is_symbolic)
        .map(|entry| (entry.name, entry.target))
        .collect();
    let mut result = SyncResult::default();
    for branch in branches {
        if cancelled() {
            break;
        }
        if branch.remote != remote || branch.upstream.is_empty() {
            result
                .skipped
                .push(format!("{}: no upstream on {remote}", branch.name));
            continue;
        }
        let Some(target) = targets.get(&branch.upstream) else {
            result
                .skipped
                .push(format!("{}: upstream is missing", branch.name));
            continue;
        };
        if &branch.commit == target {
            continue;
        }
        match update_branch(runner, path, &branch, target) {
            Ok(BranchUpdate::Updated) => result.updated += 1,
            Ok(BranchUpdate::Skipped(reason)) => {
                result.skipped.push(format!("{}: {reason}", branch.name));
            }
            Ok(BranchUpdate::Dirty(worktree)) => {
                result
                    .skipped
                    .push(format!("{}: {DIRTY_REASON}", branch.name));
                result.dirty.push(worktree);
            }
            Err(error) => result.errors.push(error),
        }
    }
    Ok(result)
}

/// upstream과 commit을 한 번에 읽는다. symbolic branch는 갱신 대상에서 제외한다.
pub(crate) fn read_branches_process<R: GitRunner + ?Sized>(
    runner: &R,
    path: &Path,
) -> Result<Vec<Branch>> {
    let output = checked(runner, path, &[
        "for-each-ref".as_ref(),
        "--format=%(refname)%00%(objectname)%00%(upstream:remoteref)%00%(upstream:remotename)%00%(symref)".as_ref(),
        "refs/heads/".as_ref(),
    ])?;
    Ok(output
        .stdout_lossy()
        .lines()
        .filter_map(|line| {
            let mut fields = line.split('\0');
            let name = fields.next()?.to_owned();
            let commit = ObjectId::parse(fields.next()?)?;
            let source = fields.next()?;
            let remote = fields.next()?.to_owned();
            // fetch refspec이 로컬 branch를 가리켜도 방금 fetch한 tracking ref만 사용한다.
            let upstream = source
                .strip_prefix("refs/heads/")
                .map_or_else(String::new, |branch| {
                    format!("refs/remotes/{remote}/{branch}")
                });
            if !fields.next()?.is_empty() {
                return None;
            }
            Some(Branch {
                name,
                commit,
                upstream,
                remote,
            })
        })
        .collect())
}

/// branch/HEAD/worktree 상태를 재검사한 후 fast-forward한다. 안전하게 갱신할 수 없으면 이유를 반환한다.
fn update_branch<R: GitRunner + ?Sized>(
    runner: &R,
    path: &Path,
    branch: &Branch,
    target: &ObjectId,
) -> Result<BranchUpdate> {
    if !refs::is_ancestor(runner, path, &branch.commit, target)? {
        return Ok(BranchUpdate::Skipped("local commits are ahead or diverged"));
    }
    if refs::resolve_commit(runner, path, &branch.name)?.as_ref() != Some(&branch.commit) {
        return Ok(BranchUpdate::Skipped("branch changed during update"));
    }
    if runner
        .open_read(path)?
        .symbolic_ref(&branch.name)?
        .is_some()
    {
        return Ok(BranchUpdate::Skipped(
            "branch became symbolic during update",
        ));
    }
    let worktrees = worktree::list(runner, path)?;
    if let Some(tree) = worktrees
        .iter()
        .find(|tree| tree.branch.as_deref() == Some(&branch.name))
    {
        return update_worktree(runner, path, branch, target, tree);
    }
    // `fetch`는 다른 worktree에 checkout된 branch도 거부하므로 `update-ref`보다 안전하다.
    // `+`를 붙이지 않아 확인 후 branch가 진행되어도 non-fast-forward 갱신을 거부한다.
    let refspec = format!("{}:{}", target.as_str(), branch.name);
    checked(
        runner,
        path,
        &[
            "fetch".as_ref(),
            "--no-tags".as_ref(),
            "--show-forced-updates".as_ref(),
            "--no-prune".as_ref(),
            "--no-prune-tags".as_ref(),
            "--no-recurse-submodules".as_ref(),
            "--no-write-fetch-head".as_ref(),
            "--no-auto-maintenance".as_ref(),
            "--refmap=".as_ref(),
            "--".as_ref(),
            ".".as_ref(),
            refspec.as_ref(),
        ],
    )?;
    Ok(BranchUpdate::Updated)
}

/// checkout된 worktree의 파일과 진행 중인 Git 작업을 보호한 뒤 fast-forward한다.
///
/// 커밋하지 않은 변경이 있으면 갱신하지 않고 [`BranchUpdate::Dirty`]를 돌려준다. 진행 중인 merge나
/// rebase가 있으면 변경을 버려도 되는 상태가 아니므로 강제 갱신 후보로도 넘기지 않는다.
fn update_worktree<R: GitRunner + ?Sized>(
    runner: &R,
    path: &Path,
    branch: &Branch,
    target: &ObjectId,
    tree: &worktree::WorktreeEntry,
) -> Result<BranchUpdate> {
    if tree.locked.is_some() || tree.prunable.is_some() || !tree.path.is_dir() {
        return Ok(BranchUpdate::Skipped("worktree is locked or unavailable"));
    }
    let clean = worktree::is_clean(runner, &tree.path)?;
    // clean 상태인 rebase/cherry-pick 중에도 HEAD를 움직이지 않도록 내부 상태를 읽기만 한다.
    if operation_in_progress(runner, &tree.path)? {
        return Ok(BranchUpdate::Skipped(
            "another Git operation is in progress",
        ));
    }
    if !clean {
        return Ok(BranchUpdate::Dirty(DirtyWorktree {
            branch: branch.name.clone(),
            path: tree.path.clone(),
            is_main: tree.is_main,
            head: branch.commit.clone(),
            target: target.clone(),
        }));
    }
    if runner
        .open_read(&tree.path)?
        .symbolic_ref("HEAD")?
        .as_deref()
        != Some(branch.name.as_str())
        || refs::resolve_commit(runner, &tree.path, "HEAD")?.as_ref() != Some(&branch.commit)
    {
        return Ok(BranchUpdate::Skipped("worktree changed during update"));
    }
    // status 확인 중 다른 도구가 worktree를 잠그거나 branch를 바꾸었는지도 확인한다.
    let fresh = worktree::list(runner, path)?;
    if !fresh.iter().any(|current| {
        current.path == tree.path
            && current.branch.as_deref() == Some(branch.name.as_str())
            && current.head.as_ref() == Some(&branch.commit)
            && current.locked.is_none()
            && current.prunable.is_none()
    }) {
        return Ok(BranchUpdate::Skipped("worktree changed during update"));
    }
    // `merge.autostash` 설정과 관계없이 stash를 만들지 않고 ignore된 파일도 보호한다.
    checked(
        runner,
        &tree.path,
        &[
            "merge".as_ref(),
            "--ff-only".as_ref(),
            "--no-autostash".as_ref(),
            "--no-overwrite-ignore".as_ref(),
            "--no-edit".as_ref(),
            "--".as_ref(),
            target.as_ref(),
        ],
    )?;
    Ok(BranchUpdate::Updated)
}

/// worktree에서 merge, rebase, cherry-pick, revert, bisect가 진행 중이면 `true`.
///
/// Git 내부 상태 파일이 있는지 읽기만 한다. 진행 중인 작업 위에서 HEAD를 움직이거나 변경을 버리면
/// 사용자가 하던 작업을 되돌릴 수 없게 된다.
fn operation_in_progress<R: GitRunner + ?Sized>(runner: &R, worktree: &Path) -> Result<bool> {
    let identity = repository::identify(runner, worktree)?;
    for marker in [
        "MERGE_HEAD",
        "CHERRY_PICK_HEAD",
        "REVERT_HEAD",
        "rebase-merge",
        "rebase-apply",
        "sequencer",
        "BISECT_LOG",
    ] {
        if identity.git_dir.join(marker).try_exists()? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// 사용자가 확인 창에서 고른 dirty worktree의 변경을 버리고 fast-forward한다 (PLAN 8.6).
///
/// 확인을 기다리는 사이 브랜치, `HEAD`, worktree 잠금이 바뀌었거나 진행 중인 Git 작업이 생겼으면 아무것도
/// 버리지 않고 이유를 돌려준다. 그대로면 추적 파일 변경([`UserApprovedForce::DiscardChanges`])과 ignore되지
/// 않은 untracked 파일([`UserApprovedForce::RemoveUntracked`])을 버린 뒤 일반 최신화와 같은 경로로
/// fast-forward한다. ignored 파일과 push하지 않은 로컬 commit은 남긴다. 로컬 commit 때문에
/// fast-forward할 수 없으면 아무것도 버리지 않는다.
///
/// # Errors
///
/// 상태 확인이나 Git 실행이 실패하면 해당 오류. 변경을 버린 뒤 fast-forward가 실패해도 오류를 돌려준다.
pub fn force_update<R: GitRunner + ?Sized>(
    runner: &R,
    repository: &Path,
    candidate: &DirtyWorktree,
) -> Result<Option<&'static str>> {
    let branch = Branch {
        name: candidate.branch.clone(),
        commit: candidate.head.clone(),
        upstream: String::new(),
        remote: String::new(),
    };
    if refs::resolve_commit(runner, repository, &branch.name)?.as_ref() != Some(&branch.commit) {
        return Ok(Some("branch changed after the check"));
    }
    if !refs::is_ancestor(runner, repository, &branch.commit, &candidate.target)? {
        return Ok(Some("local commits are ahead or diverged"));
    }
    let worktrees = worktree::list(runner, repository)?;
    let Some(tree) = worktrees.iter().find(|tree| {
        tree.path == candidate.path
            && tree.branch.as_deref() == Some(branch.name.as_str())
            && tree.head.as_ref() == Some(&branch.commit)
    }) else {
        return Ok(Some("worktree changed after the check"));
    };
    if tree.locked.is_some() || tree.prunable.is_some() || !tree.path.is_dir() {
        return Ok(Some("worktree is locked or unavailable"));
    }
    if operation_in_progress(runner, &tree.path)? {
        return Ok(Some("another Git operation is in progress"));
    }
    // 목록과 실제 worktree의 `HEAD`가 다른 경우(다른 도구가 막 checkout한 경우)를 한 번 더 막는다.
    if runner
        .open_read(&tree.path)?
        .symbolic_ref("HEAD")?
        .as_deref()
        != Some(branch.name.as_str())
        || refs::resolve_commit(runner, &tree.path, "HEAD")?.as_ref() != Some(&branch.commit)
    {
        return Ok(Some("worktree changed after the check"));
    }
    approved(runner, &tree.path, UserApprovedForce::DiscardChanges)?;
    approved(runner, &tree.path, UserApprovedForce::RemoveUntracked)?;
    Ok(
        match update_worktree(runner, repository, &branch, &candidate.target, tree)? {
            BranchUpdate::Updated => None,
            BranchUpdate::Skipped(reason) => Some(reason),
            // submodule 안의 변경은 `reset`·`clean`이 건드리지 않으므로 남을 수 있다.
            BranchUpdate::Dirty(_) => {
                Some("changes remain after discarding (for example in a submodule)")
            }
        },
    )
}

/// 사용자 승인 전용 명령을 실행하고, 실패하면 오류로 바꿔 다음 단계를 막는다.
fn approved<R: GitRunner + ?Sized>(
    runner: &R,
    worktree: &Path,
    command: UserApprovedForce<'_>,
) -> Result<GitOutput> {
    let output = runner.run_approved(worktree, command)?;
    if output.success() {
        Ok(output)
    } else {
        Err(output.failure(command.subcommand()))
    }
}

/// Git 실패를 오류로 바꿔 후속 변경을 막는다.
fn checked<R: GitRunner + ?Sized>(runner: &R, path: &Path, args: &[&OsStr]) -> Result<GitOutput> {
    let output = runner.run(path, args)?;
    if output.success() {
        Ok(output)
    } else {
        Err(output.failure(&crate::git::runner::describe_subcommand(args)))
    }
}
