// SPDX-License-Identifier: GPL-3.0-only

//! 저장소 줄 작업(Scan, Details, Clean 전 검사, Clean 실행, Update)을 저장소별 queue로 실행한다.
//!
//! 서로 다른 저장소의 작업은 종류와 상관없이 같은 상한 안에서 동시에 실행하고, 같은 저장소에는
//! 작업 하나만 둔다. 끝난 저장소부터 그 줄만 갱신하므로 다른 저장소의 버튼은 계속 쓸 수 있다.

use super::maintenance::MaintenanceMode;
use super::state::{SummaryOutcome, TrayStatus};
use super::tasks::{CleanReport, ScanReport, ScanScope};
use super::{
    App, CleanupOwner, RepositoryTask, ScanPurpose, cleanup_progress_to_ui, deliver_to_ui,
    maintenance, tasks,
};
use crate::error::{CleanupError, Result};
use crate::git::repository::RepositoryId;
use crate::jobs::batch::{PlanTotals, ResultTotals};
use crate::jobs::{self, Job};

impl App {
    /// 저장소 하나에 작업을 요청한다. 그 저장소에 다른 작업이 있거나 줄 작업을 받지 않는 상태면
    /// 무시하고 `false`를 돌려준다.
    pub(super) fn request_repository_task(&self, id: RepositoryId, task: RepositoryTask) -> bool {
        if self.repository_busy(id) || !self.queue_repository_task(id, task) {
            log::info!("{task:?} ignored: the repository is busy");
            return false;
        }
        self.set_notice("");
        self.start_ready_repository_jobs();
        true
    }

    /// queue에 작업을 넣기만 한다. 같은 저장소의 다른 작업 여부는 호출자가 확인한다.
    ///
    /// 정리 실행은 그 저장소의 정리 흐름 안에서 이어지므로 [`App::repository_busy`] 검사를 거치지
    /// 않고 여기로 바로 들어온다.
    pub(super) fn queue_repository_task(&self, id: RepositoryId, task: RepositoryTask) -> bool {
        if self.rows_locked() {
            return false;
        }
        let queued = self.repository_jobs.borrow_mut().enqueue(id, task);
        if queued {
            self.pause_maintenance();
        }
        queued
    }

    /// 다른 저장소의 작업을 기다리지 않고 Scan 대상들을 queue에 넣는다.
    ///
    /// 이미 다른 작업이 있는 저장소는 건너뛴다. 최신화나 정리 중인 저장소를 동시에 검사하지 않기
    /// 위해서다.
    pub(super) fn enqueue_scans(&self, scope: ScanScope) {
        if self.rows_locked() {
            return;
        }
        let targets: Vec<RepositoryId> = self
            .repositories
            .borrow()
            .iter()
            .filter(|entry| match scope {
                ScanScope::Enabled => entry.config.enabled,
                ScanScope::Only(id) => entry.config.id == id,
            })
            .map(|entry| entry.config.id)
            .collect();
        if !self.scan_batch.get() {
            *self.scan_totals.borrow_mut() = PlanTotals::default();
            self.scan_completed.set(0);
            self.scan_cancelled.set(false);
        }
        let mut queued = 0;
        for id in targets {
            if !self.repository_busy(id) && self.queue_repository_task(id, RepositoryTask::Scan) {
                queued += 1;
            }
        }
        if queued > 0 {
            self.scan_batch.set(true);
            self.set_notice("");
            self.start_ready_repository_jobs();
        } else if !self.scan_batch.get() {
            self.set_last_result("No repositories to scan");
        }
    }

    /// 빈 실행 자리를 채운다. 결과 전달은 UI event loop로 보내므로 화면에서 Git을 기다리지 않는다.
    pub(super) fn start_ready_repository_jobs(&self) {
        let failures = self
            .repository_jobs
            .borrow_mut()
            .start_ready(|id, task| self.spawn_repository_task(id, task));
        for (id, task, error) in failures {
            log::error!("failed to start {task:?}: {error}");
            self.fail_repository_task(id, task, CleanupError::Io(error));
        }
        // worker가 하나도 만들어지지 않은 경우에도 timer와 등록 대기를 복구한다.
        self.after_repository_jobs_changed();
    }

    /// queue 상태가 바뀐 뒤 Scan 묶음 결과, 화면, 미뤄 둔 등록과 주기 timer를 맞춘다.
    pub(super) fn after_repository_jobs_changed(&self) {
        self.finish_scan_batch_if_done();
        self.refresh_busy();
        self.after_background_work();
    }

    /// 작업 종류에 맞는 worker를 만든다. 결과는 UI thread의 [`App::finish_repository_task`]로 온다.
    ///
    /// 진행 문구는 정리만 확인 창으로 보낸다. 나머지는 저장소 줄 상태와 하단의 종류별 개수로 보여준다.
    fn spawn_repository_task(
        &self,
        id: RepositoryId,
        task: RepositoryTask,
    ) -> std::io::Result<Job> {
        match task {
            RepositoryTask::Scan => jobs::spawn(
                "scan-repository",
                move |cancel| tasks::scan(ScanScope::Only(id), false, cancel, &mut |_| {}),
                move |report| {
                    deliver_to_ui(move |app| {
                        app.finish_repository_task(id, |app| app.record_queued_scan(id, report));
                    });
                },
            ),
            RepositoryTask::Details | RepositoryTask::CleanScan => {
                let purpose = if task == RepositoryTask::Details {
                    ScanPurpose::Details(id)
                } else {
                    ScanPurpose::Clean(id)
                };
                let want_detail = task == RepositoryTask::Details;
                jobs::spawn(
                    "scan-repository",
                    move |cancel| {
                        tasks::scan(ScanScope::Only(id), want_detail, cancel, &mut |_| {})
                    },
                    move |report| {
                        deliver_to_ui(move |app| {
                            app.finish_repository_task(id, |app| app.finish_scan(purpose, report));
                        });
                    },
                )
            }
            RepositoryTask::Cleanup => {
                let pending = self.queued_cleanup.borrow_mut().take().ok_or_else(|| {
                    std::io::Error::other("the confirmed cleanup plan is missing")
                })?;
                jobs::spawn(
                    "cleanup-repository",
                    move |cancel| tasks::clean(&pending, cancel, &mut cleanup_progress_to_ui),
                    move |report| {
                        deliver_to_ui(move |app| {
                            app.finish_repository_task(id, |app| app.finish_cleanup(report));
                        });
                    },
                )
            }
            RepositoryTask::Update => jobs::spawn(
                "repository-update",
                move |cancel| {
                    maintenance::run(
                        &tasks::data_dir()?,
                        ScanScope::Only(id),
                        MaintenanceMode::Update,
                        cancel,
                        &mut |_| {},
                    )
                },
                move |report| {
                    deliver_to_ui(move |app| {
                        app.finish_repository_task(id, |app| {
                            app.finish_maintenance(report, true, ScanScope::Only(id));
                        });
                    });
                },
            ),
            RepositoryTask::UpdateReview => jobs::spawn(
                "repository-update-review",
                move |cancel| {
                    maintenance::run(
                        &tasks::data_dir()?,
                        ScanScope::Only(id),
                        MaintenanceMode::Review,
                        cancel,
                        &mut |_| {},
                    )
                },
                move |report| {
                    deliver_to_ui(move |app| {
                        app.finish_repository_task(id, |app| {
                            app.finish_update_review(report, ScanScope::Only(id));
                        });
                    });
                },
            ),
        }
    }

    /// 완료한 저장소의 worker를 회수하고 결과를 반영한 뒤 다음 대기 작업을 시작한다.
    ///
    /// 결과를 반영하기 전에 회수해야 그 저장소의 버튼이 다시 켜지고, 결과 처리 중 이어지는 작업
    /// (확인 뒤 정리 실행 등)을 같은 저장소에 넣을 수 있다.
    fn finish_repository_task(&self, id: RepositoryId, finish: impl FnOnce(&App)) {
        self.repository_jobs.borrow_mut().finish(id);
        finish(self);
        self.start_ready_repository_jobs();
    }

    /// worker를 만들지 못한 작업을 실패 결과로 끝낸다. 정리 흐름이 남아 버튼이 막히지 않게 한다.
    fn fail_repository_task(&self, id: RepositoryId, task: RepositoryTask, error: CleanupError) {
        match task {
            RepositoryTask::Scan => self.record_queued_scan(id, Some(Err(error))),
            RepositoryTask::Details => self.finish_scan(ScanPurpose::Details(id), Some(Err(error))),
            RepositoryTask::CleanScan => self.finish_scan(ScanPurpose::Clean(id), Some(Err(error))),
            RepositoryTask::Cleanup => self.finish_cleanup(None),
            RepositoryTask::Update => {
                self.finish_maintenance(Some(Err(error)), true, ScanScope::Only(id));
            }
            RepositoryTask::UpdateReview => {
                self.finish_update_review(Some(Err(error)), ScanScope::Only(id));
            }
        }
    }

    /// 취소로 시작하기 전에 버린 작업을 뒷정리한다. worker가 없어 완료 이벤트가 오지 않는다.
    ///
    /// 정리 흐름에 속한 작업은 흐름을 끝내 확인 창과 버튼이 원래대로 돌아오게 한다.
    pub(super) fn release_discarded(&self, discarded: Vec<(RepositoryId, RepositoryTask)>) {
        for (id, task) in discarded {
            if self.cleanup_owner.get() != Some(CleanupOwner::Repository(id)) {
                continue;
            }
            match task {
                RepositoryTask::Cleanup => self.finish_cleanup(Some(CleanReport {
                    totals: ResultTotals::default(),
                    problems: Vec::new(),
                    summaries: Vec::new(),
                    cancelled: true,
                    force_updated: 0,
                    finished_at: tasks::now_secs(),
                })),
                RepositoryTask::CleanScan | RepositoryTask::UpdateReview => self.end_cleanup_flow(),
                RepositoryTask::Scan | RepositoryTask::Details | RepositoryTask::Update => {}
            }
        }
    }

    /// 검사 결과를 합계에 더한다. 다른 저장소의 요약과 실행 상태는 유지한다.
    fn record_queued_scan(&self, id: RepositoryId, report: Option<Result<ScanReport>>) {
        if let Some(Ok(report)) = report.as_ref() {
            let mut totals = self.scan_totals.borrow_mut();
            totals.repositories += report.totals.repositories;
            totals.worktrees += report.totals.worktrees;
            totals.branches += report.totals.branches;
            totals.custom_refs += report.totals.custom_refs;
            totals.skipped += report.totals.skipped;
            totals.errors += report.totals.errors;
            self.scan_completed
                .set(self.scan_completed.get() + report.scanned);
        } else {
            self.scan_totals.borrow_mut().errors += 1;
            self.scan_completed.set(self.scan_completed.get() + 1);
            let message = match report.as_ref() {
                Some(Err(error)) => error.to_string(),
                _ => String::from("Scan stopped by an internal error"),
            };
            self.update_summary(id, |summary| {
                summary.outcome = SummaryOutcome::Failed(message);
            });
        }
        self.finish_scan(ScanPurpose::Scan(id), report);
    }

    /// queue에 Scan 작업이 더 없으면 묶음 합계를 tray 결과로 남긴다.
    ///
    /// 다른 종류의 작업이 남아 있어도 Scan 묶음은 따로 끝낸다.
    fn finish_scan_batch_if_done(&self) {
        if !self.scan_batch.get() {
            return;
        }
        let scanning = self
            .repository_jobs
            .borrow()
            .tasks()
            .any(|(_, task, _)| task == RepositoryTask::Scan);
        if scanning {
            return;
        }
        self.scan_batch.set(false);
        let totals = *self.scan_totals.borrow();
        let mut summary = super::text::scan_summary(self.scan_completed.get(), &totals);
        if self.scan_cancelled.get() {
            summary.push_str(" (cancelled)");
        }
        self.set_last_result(&summary);
        self.set_status(if totals.errors > 0 {
            TrayStatus::Error
        } else {
            TrayStatus::Idle
        });
    }
}
