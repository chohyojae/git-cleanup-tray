// SPDX-License-Identifier: GPL-3.0-only

//! application service: tray, 창들, background 작업을 하나의 상태로 묶는다 (PLAN 11장).
//!
//! tray가 application lifetime의 기준이다. 메인 창·확인 dialog·상세·편집·설정·About 창은 필요할
//! 때만 만들고, 닫으면 instance를 drop해 idle 메모리를 tray 수준으로 되돌린다.
//!
//! ```text
//! 저장소 줄 작업 : 저장소별 queue의 worker(Scan / Details / Clean 전 검사 / Clean 실행 / Update) → 그 줄만 갱신
//! Clean        : 검사 → 확인 dialog(체크한 항목만 남김) → 실행(저장소별 동시 Execute + 이력 저장) → 결과 표시
//! 전체 작업     : worker 하나(Clean All, Update All, 주기 작업). 실행 중에는 다른 작업을 받지 않는다
//! 저장 작업     : worker(repositories.json·config.json 읽기 → 변경 → 저장) → 목록·설정 갱신
//! ```
//!
//! 저장소 줄 작업은 서로 다른 저장소끼리 제한된 수만큼 동시에 실행하고, 같은 저장소에는 하나만
//! 둔다. 그래서 한 저장소를 최신화하는 동안에도 다른 저장소의 버튼은 쓸 수 있다. 전체 작업은
//! 저장소 줄 작업·저장 작업과 겹치지 않는다 (PLAN 19장).

pub mod commands;
pub mod maintenance;
pub mod registration;
mod repository_jobs;
mod schedule;
pub mod selection;
pub mod state;
pub mod tasks;
pub mod text;
mod windows;

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};

use slint::{ComponentHandle, PlatformError, VecModel};

use crate::error::Result as CleanupResult;
use crate::git::repository::RepositoryId;
use crate::jobs::batch::PlanTotals;
use crate::jobs::cancellation::CancellationToken;
use crate::jobs::queue::RepositoryQueue;
use crate::jobs::{self, Job};
use crate::storage::repository_store::RepositoryConfig;
use crate::storage::settings_store::{AppSettings, MaintenanceInterval};
use crate::ui::{
    AboutWindow, AppTray, CleanupDialog, DetailWindow, DialogStage, MainWindow, RepositoryEditor,
    RepositoryRowData, SettingsWindow,
};
use commands::AppCommand;
use maintenance::MaintenanceMode;
use registration::{RegistrationQueue, RegistrationReport};
use state::{RepositoryEntry, RepositorySummary, TrayStatus};
use tasks::{
    ChangeError, CleanReport, LoadedState, PendingCleanup, RepositoryChange, ScanReport, ScanScope,
};

/// UI thread에서만 쓰는 application 상태.
struct App {
    /// 앱 lifetime 동안 떠 있는 tray icon.
    tray: AppTray,
    /// 메인 창과 그 목록 model. 닫혀 있으면 `None`.
    main_window: RefCell<Option<MainView>>,
    /// Clean 확인·결과 dialog.
    cleanup_dialog: RefCell<Option<CleanupDialog>>,
    /// 저장소 상세 창.
    detail_window: RefCell<Option<DetailWindow>>,
    /// 저장소 설정 편집 창과 대상 저장소.
    editor: RefCell<Option<EditorView>>,
    /// 설정 창.
    settings_window: RefCell<Option<SettingsWindow>>,
    /// About 창.
    about_window: RefCell<Option<AboutWindow>>,
    /// 마지막 작업 결과 상태 (Idle, Error 등). 실행 중 상태는 [`App::activity`]가 작업에서 계산한다.
    status: Cell<TrayStatus>,
    /// 모든 저장소를 다루는 작업 (시작 시 로드, Clean All, Update All, 주기 작업).
    job: RefCell<Option<RunningJob>>,
    /// 저장소 줄 작업의 실행·대기 목록. 저장소마다 작업 하나만 둔다.
    repository_jobs: RefCell<RepositoryQueue<RepositoryTask>>,
    /// 저장소 목록 변경, 일괄 등록, 설정 저장. 같은 파일을 겹쳐 쓰지 않도록 하나만 실행한다.
    store_job: RefCell<Option<StoreJob>>,
    /// 진행 중인 Scan 묶음이 있는지. 묶음이 끝나면 합계를 tray 결과로 남긴다.
    scan_batch: Cell<bool>,
    /// 현재 묶음에서 끝난 검사의 합계. 상세 계획은 보관하지 않는다.
    scan_totals: RefCell<PlanTotals>,
    /// 현재 묶음에서 완료한 저장소 수.
    scan_completed: Cell<usize>,
    /// 현재 검사 묶음을 사용자가 취소했는지.
    scan_cancelled: Cell<bool>,
    /// Clean 확인 창을 쓰는 정리 흐름의 대상. 검사 시작부터 실행 결과까지 유지한다.
    cleanup_owner: Cell<Option<CleanupOwner>>,
    /// 사용자 확인을 기다리는 정리 계획. dialog를 닫거나 실행을 시작하면 비운다.
    pending: RefCell<Option<PendingCleanup>>,
    /// 저장소 하나의 확인된 계획. queue에서 실행 자리가 나면 worker로 넘긴다.
    queued_cleanup: RefCell<Option<PendingCleanup>>,
    /// 등록 저장소와 화면 요약. 시작 시 한 번 읽고 작업 결과로 갱신한다. 저장소 수에 비례해 작다.
    repositories: RefCell<Vec<RepositoryEntry>>,
    /// 화면 동작에 필요한 설정 사본 (좌클릭 동작, 설정 창 초기값). worker는 파일을 새로 읽는다.
    settings: RefCell<AppSettings>,
    /// 전체 작업·저장 작업의 진행 상황 문구. 나중에 연 메인 창에도 보여주기 위해 들고 있는다.
    /// 저장소 줄 작업의 진행 문구는 queue 상태에서 그때그때 만든다.
    progress: RefCell<String>,
    /// 메인 창 하단 안내 문구.
    notice: RefCell<String>,
    /// 작업 중 들어온 폴더 경로를 보관한다.
    registration_queue: RefCell<RegistrationQueue>,
    /// 드롭 이벤트를 한 묶음으로 모으는 일회성 timer.
    registration_timer: slint::Timer,
    /// 주기 작업의 남은 시간. 다른 작업 중에는 흐르지 않는다.
    schedule: RefCell<schedule::Schedule>,
    /// 주기 작업 하나만 예약하는 일회성 timer.
    maintenance_timer: slint::Timer,
    /// native 폴더 선택 창의 중복 열기를 막는다.
    folder_picker_open: Cell<bool>,
}

/// 메인 창과 목록 model. 창을 닫으면 함께 drop한다.
struct MainView {
    /// 창 instance.
    window: MainWindow,
    /// 저장소 목록 model. 바뀐 줄만 갱신하도록 재사용한다 (AGENTS 4.2).
    rows: Rc<VecModel<RepositoryRowData>>,
}

/// 편집 창과 편집 중인 저장소.
struct EditorView {
    /// 창 instance.
    window: RepositoryEditor,
    /// 편집 대상.
    id: RepositoryId,
}

/// 실행 중인 전체 작업.
struct RunningJob {
    /// worker thread.
    job: Job,
    /// 사용자가 취소할 수 있는 작업인지 (Scan, Clean, Update). 시작 시 로드는 취소하지 않는다.
    cancellable: bool,
    /// 실행하는 동안 tray tooltip에 보여줄 상태. 로드처럼 알릴 필요 없는 작업은 `Idle`.
    activity: TrayStatus,
}

/// 실행 중인 저장 작업.
struct StoreJob {
    /// worker thread. 짧은 파일 작업이라 취소하지 않는다.
    job: Job,
    /// 설정을 바꾸는 저장소. 저장하는 동안 그 줄의 다른 작업을 막는다. 등록·설정 저장은 `None`.
    target: Option<RepositoryId>,
}

/// Clean 확인 창을 쓰는 정리 흐름의 대상.
///
/// 확인 창이 하나뿐이라 정리 흐름은 한 번에 하나만 진행한다. 저장소 하나의 정리 중에는 다른
/// 저장소의 Clean만 막고, Scan·Update 등은 받는다.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CleanupOwner {
    /// Clean All. 확인을 기다리는 동안에도 다른 작업을 받지 않는다.
    All,
    /// 저장소 하나의 Clean.
    Repository(RepositoryId),
}

/// 저장소별 queue에 넣는 작업 종류.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RepositoryTask {
    /// 개별 Scan과 Scan All. 결과를 Scan 묶음 합계에 더한다.
    Scan,
    /// 상세 화면용 검사.
    Details,
    /// Clean 확인 창을 띄우기 전 검사.
    CleanScan,
    /// 확인 창에서 고른 항목 정리.
    Cleanup,
    /// fetch와 로컬 브랜치 최신화.
    Update,
    /// Update & Clean의 최신화와 확인 창을 띄우기 전 검사.
    UpdateReview,
}

impl RepositoryTask {
    /// 저장소 줄에 보여줄 상태 문구. 실행 자리를 기다리는 중이면 `running`이 `false`.
    fn label(self, running: bool) -> &'static str {
        match (self, running) {
            (Self::Scan | Self::Details | Self::CleanScan, true) => "Scanning…",
            (Self::Cleanup, true) => "Cleaning…",
            (Self::Update | Self::UpdateReview, true) => "Updating…",
            (Self::Scan, false) => "Queued for scan",
            (Self::Cleanup, false) => "Queued for cleanup",
            (Self::Update | Self::UpdateReview, false) => "Queued for update",
            (Self::Details | Self::CleanScan, false) => "Queued",
        }
    }

    /// 실행하는 동안 tray tooltip에 보여줄 상태.
    fn activity(self) -> TrayStatus {
        match self {
            Self::Scan | Self::Details | Self::CleanScan => TrayStatus::Scanning,
            Self::Cleanup => TrayStatus::CleaningUp,
            Self::Update | Self::UpdateReview => TrayStatus::Updating,
        }
    }
}

/// Scan을 시작한 이유. 결과를 받은 뒤 할 일이 다르다.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScanPurpose {
    /// enabled 저장소 전체 요약.
    ScanAll,
    /// enabled 저장소 전체 정리.
    CleanAll,
    /// 저장소 하나 요약.
    Scan(RepositoryId),
    /// 저장소 하나 정리. Clean All 확인 설정과 상관없이 항상 확인한다.
    Clean(RepositoryId),
    /// 저장소 하나 상세 화면.
    Details(RepositoryId),
}

impl ScanPurpose {
    /// Scan 범위.
    fn scope(self) -> ScanScope {
        match self {
            Self::ScanAll | Self::CleanAll => ScanScope::Enabled,
            Self::Scan(id) | Self::Clean(id) | Self::Details(id) => ScanScope::Only(id),
        }
    }

    /// 결과로 정리 단계에 들어가는지.
    fn cleans(self) -> bool {
        matches!(self, Self::CleanAll | Self::Clean(_))
    }
}

thread_local! {
    /// UI thread의 application 상태. worker 결과 callback은 `Send`여야 해서 `Rc`를 잡을 수 없으므로,
    /// UI thread에서 실행될 때 여기서 꺼내 쓴다.
    static APP: RefCell<Option<Rc<App>>> = const { RefCell::new(None) };
}

/// UI thread의 [`App`]에 `f`를 적용한다. 앱이 이미 종료 중이면 아무것도 하지 않는다.
///
/// `f` 실행 중에 Slint callback이 다시 들어와도 `APP` borrow와 겹치지 않도록 `Rc`를 꺼낸 뒤 호출한다.
fn with_app(f: impl FnOnce(&App)) {
    let app = APP.with(|slot| slot.borrow().clone());
    if let Some(app) = app {
        f(&app);
    }
}

/// worker thread에서 UI thread로 `f`를 넘긴다. event loop가 이미 끝났으면 버린다.
fn deliver_to_ui(f: impl FnOnce(&App) + Send + 'static) {
    if let Err(error) = slint::invoke_from_event_loop(move || with_app(f)) {
        log::debug!("dropping job result after event loop ended: {error}");
    }
}

/// worker thread의 진행 상황 문구를 UI thread로 넘기는 callback.
fn progress_to_ui(text: String) {
    deliver_to_ui(move |app| app.set_progress(text));
}

/// 정리 worker의 진행 상황 문구를 UI thread의 확인 dialog로 넘기는 callback.
fn cleanup_progress_to_ui(text: String) {
    deliver_to_ui(move |app| app.set_cleanup_progress(text));
}

/// tray를 띄우고 Slint event loop를 실행한다. 사용자가 Quit을 선택하면 반환한다.
///
/// 시작 시 설정·저장소 목록만 읽고 Scan은 하지 않는다 (PLAN 28장). 종료할 때 실행 중인 작업이 있으면
/// 취소를 요청하고, 진행 중인 저장소가 끝날 때까지 기다린 뒤 반환한다. 삭제 도중에 process가 끝나
/// Git lock 파일이 남는 일을 막기 위해서다.
///
/// # Errors
///
/// Slint backend 초기화나 event loop 실행에 실패하면 [`PlatformError`].
pub fn run() -> Result<(), PlatformError> {
    let app = Rc::new(App {
        tray: AppTray::new()?,
        main_window: RefCell::new(None),
        cleanup_dialog: RefCell::new(None),
        detail_window: RefCell::new(None),
        editor: RefCell::new(None),
        settings_window: RefCell::new(None),
        about_window: RefCell::new(None),
        status: Cell::new(TrayStatus::Idle),
        job: RefCell::new(None),
        repository_jobs: RefCell::new(RepositoryQueue::default()),
        store_job: RefCell::new(None),
        scan_batch: Cell::new(false),
        scan_totals: RefCell::new(PlanTotals::default()),
        scan_completed: Cell::new(0),
        scan_cancelled: Cell::new(false),
        cleanup_owner: Cell::new(None),
        pending: RefCell::new(None),
        queued_cleanup: RefCell::new(None),
        repositories: RefCell::new(Vec::new()),
        settings: RefCell::new(AppSettings::default()),
        progress: RefCell::new(String::new()),
        notice: RefCell::new(String::new()),
        registration_queue: RefCell::new(RegistrationQueue::default()),
        registration_timer: slint::Timer::default(),
        schedule: RefCell::new(schedule::Schedule::default()),
        maintenance_timer: slint::Timer::default(),
        folder_picker_open: Cell::new(false),
    });
    connect_tray(&app.tray);
    APP.with(|slot| *slot.borrow_mut() = Some(Rc::clone(&app)));
    app.start_job(
        "load",
        false,
        TrayStatus::Idle,
        |_| tasks::load_state(),
        App::finish_load,
    );
    drop(app);

    log::info!("tray started");
    // 보이는 SystemTrayIcon이 있는 동안 loop가 유지되지만, 창을 모두 닫는 순간에도 확실히
    // 살아 있도록 quit_event_loop()가 불릴 때까지 실행한다.
    let result = slint::run_event_loop_until_quit();

    let app = APP.with(|slot| slot.borrow_mut().take());
    if let Some(app) = app {
        app.repository_jobs.borrow_mut().join();
        if let Some(running) = app.job.borrow_mut().take() {
            log::info!("waiting for the running job to stop");
            running.job.cancel();
            running.job.join();
        }
        // 저장 작업은 파일 하나를 쓰는 짧은 작업이라 취소하지 않고 끝까지 기다린다.
        if let Some(store) = app.store_job.borrow_mut().take() {
            store.job.join();
        }
    }
    log::info!("tray stopped");
    result
}

/// tray 메뉴 callback을 [`AppCommand`]로 바꿔 [`dispatch`]에 연결한다.
fn connect_tray(tray: &AppTray) {
    tray.on_icon_clicked(|| dispatch(AppCommand::TrayClicked));
    tray.on_open_requested(|| dispatch(AppCommand::OpenMainWindow));
    tray.on_scan_all_requested(|| dispatch(AppCommand::ScanAll));
    tray.on_update_all_requested(|| dispatch(AppCommand::UpdateAll));
    tray.on_update_clean_all_requested(|| dispatch(AppCommand::UpdateCleanAll));
    tray.on_clean_all_requested(|| dispatch(AppCommand::CleanAll));
    tray.on_settings_requested(|| dispatch(AppCommand::OpenSettings));
    tray.on_about_requested(|| dispatch(AppCommand::ShowAbout));
    tray.on_quit_requested(|| dispatch(AppCommand::Quit));
}

/// tray와 창에서 들어온 요청을 처리한다. UI thread에서만 호출된다.
fn dispatch(command: AppCommand) {
    log::debug!("command: {command:?}");
    with_app(|app| match command {
        AppCommand::OpenMainWindow => app.open_main_window(),
        AppCommand::TrayClicked => {
            let open = app.settings.borrow().open_on_left_click;
            if open {
                app.open_main_window();
            }
        }
        AppCommand::ScanAll => app.start_scan(ScanPurpose::ScanAll),
        AppCommand::UpdateAll => app.start_maintenance(MaintenanceMode::Update),
        AppCommand::UpdateRepository(id) => {
            app.request_repository_task(id, RepositoryTask::Update);
        }
        AppCommand::UpdateCleanAll => app.start_update_review(None),
        AppCommand::UpdateCleanRepository(id) => app.start_update_review(Some(id)),
        AppCommand::CleanAll => app.start_scan(ScanPurpose::CleanAll),
        AppCommand::CancelJob => app.cancel_job(),
        AppCommand::AddRepository => app.pick_repository_folder(),
        AppCommand::ScanRepository(id) => app.start_scan(ScanPurpose::Scan(id)),
        AppCommand::CleanRepository(id) => app.start_scan(ScanPurpose::Clean(id)),
        AppCommand::ShowDetails(id) => app.start_scan(ScanPurpose::Details(id)),
        AppCommand::EditRepository(id) => app.open_editor(id),
        AppCommand::ToggleRepository(id) => {
            let enabled = app.find_config(id).map(|config| config.enabled);
            if let Some(enabled) = enabled {
                app.change_repositories(RepositoryChange::SetEnabled(id, !enabled), false);
            }
        }
        AppCommand::RemoveRepository(id) => {
            app.change_repositories(RepositoryChange::Remove(id), false);
        }
        AppCommand::OpenFolder(id) => app.open_repository_path(id, false),
        AppCommand::OpenTerminal(id) => app.open_repository_path(id, true),
        AppCommand::OpenSettings => app.open_settings(),
        AppCommand::ShowAbout => app.open_about(),
        AppCommand::Quit => app.quit(),
    });
}

impl App {
    /// 모든 저장소를 다루는 작업이 실행 중이거나 Clean All 확인을 기다리는 중이면 `true`.
    ///
    /// 이때는 저장소 줄 작업도 받지 않는다. 전체 작업은 worker가 읽은 목록으로 화면을 맞추므로
    /// 그 사이 다른 작업이 목록이나 요약을 바꾸면 결과가 섞인다.
    fn exclusive(&self) -> bool {
        self.job.borrow().is_some() || self.cleanup_owner.get() == Some(CleanupOwner::All)
    }

    /// 저장소 줄 작업을 받지 않는 상태면 `true`. 전체 작업 중이거나 queue 취소를 기다리는 중이다.
    fn rows_locked(&self) -> bool {
        self.exclusive() || self.repository_jobs.borrow().is_cancelling()
    }

    /// 저장소 줄 작업, 저장 작업, 저장소 하나의 정리 흐름 중 하나라도 진행 중이면 `true`.
    fn local_work(&self) -> bool {
        self.repository_jobs.borrow().has_work()
            || self.store_job.borrow().is_some()
            || matches!(self.cleanup_owner.get(), Some(CleanupOwner::Repository(_)))
    }

    /// 실행 중이거나 기다리는 작업이 하나라도 있으면 `true`. 전체 작업과 주기 timer는 이때 시작하지 않는다.
    fn is_busy(&self) -> bool {
        self.exclusive() || self.local_work()
    }

    /// `id` 저장소에 실행·대기·확인 중인 작업이 있으면 `true`. 같은 저장소의 작업을 겹치지 않는다.
    fn repository_busy(&self, id: RepositoryId) -> bool {
        self.repository_jobs.borrow().contains(id)
            || self.cleanup_owner.get() == Some(CleanupOwner::Repository(id))
            || self
                .store_job
                .borrow()
                .as_ref()
                .is_some_and(|store| store.target == Some(id))
    }

    /// 폴더 등록 worker를 지금 시작할 수 없으면 `true`. 대기 목록에 보관했다가 나중에 처리한다.
    fn registration_blocked(&self) -> bool {
        self.exclusive() || self.store_job.borrow().is_some() || self.folder_picker_open.get()
    }

    /// tray 상태를 바꾸고 화면에 반영한다.
    fn set_status(&self, status: TrayStatus) {
        self.status.set(status);
        self.refresh_busy();
    }

    /// 지금 tooltip에 보여줄 상태. 실행 중인 작업이 있으면 그 상태, 없으면 마지막 결과 상태.
    ///
    /// 저장소 줄 작업이 여러 개면 정리 > 최신화 > 검사 순으로 하나만 보여준다.
    fn activity(&self) -> TrayStatus {
        if let Some(running) = self.job.borrow().as_ref()
            && running.activity != TrayStatus::Idle
        {
            return running.activity;
        }
        let queue = self.repository_jobs.borrow();
        queue
            .tasks()
            .map(|(_, task, _)| task.activity())
            .max_by_key(|activity| match activity {
                TrayStatus::CleaningUp => 3,
                TrayStatus::Updating => 2,
                _ => 1,
            })
            .unwrap_or_else(|| self.status.get())
    }

    /// 작업 상태를 tray, 메인 창 버튼, 저장소 줄, 진행 문구에 반영한다.
    ///
    /// `job`/`repository_jobs`/`store_job`/`cleanup_owner`를 바꾼 뒤에 호출해야 값이 맞는다.
    fn refresh_busy(&self) {
        let busy = self.is_busy();
        let locked = self.rows_locked();
        let status = self.activity();
        self.tray.set_busy(busy);
        self.tray.set_scan_blocked(locked);
        let label = if status == TrayStatus::Idle {
            ""
        } else {
            status.label()
        };
        self.tray.set_status(label.into());
        let can_cancel = self
            .job
            .borrow()
            .as_ref()
            .is_some_and(|running| running.cancellable)
            || self.repository_jobs.borrow().has_work();
        if let Some(view) = self.main_window.borrow().as_ref() {
            view.window.set_busy(busy);
            view.window.set_locked(locked);
            view.window.set_saving(self.store_job.borrow().is_some());
            view.window
                .set_clean_blocked(self.cleanup_owner.get().is_some());
            view.window
                .set_picking_folders(self.folder_picker_open.get());
            view.window.set_can_cancel(can_cancel);
        }
        self.refresh_progress();
        self.refresh_rows();
    }

    /// 메인 창 하단 진행 문구를 현재 작업에 맞춘다.
    fn refresh_progress(&self) {
        if let Some(view) = self.main_window.borrow().as_ref() {
            view.window.set_progress(self.progress_text().into());
        }
    }

    /// 메인 창 하단 진행 문구.
    ///
    /// 전체 작업과 저장 작업은 worker가 보낸 문구를, 저장소 줄 작업은 queue의 종류별 개수를 쓴다.
    fn progress_text(&self) -> String {
        let progress = self.progress.borrow();
        if self.job.borrow().is_some() || !progress.is_empty() {
            return progress.clone();
        }
        let queue = self.repository_jobs.borrow();
        if !queue.has_work() {
            return String::new();
        }
        if queue.is_cancelling() {
            return format!(
                "Cancelling: waiting for {} running repositories…",
                queue.running_count()
            );
        }
        let mut work = text::RepositoryWork {
            scanned: if self.scan_batch.get() {
                self.scan_completed.get()
            } else {
                0
            },
            ..text::RepositoryWork::default()
        };
        for (_, task, running) in queue.tasks() {
            if !running {
                work.queued += 1;
                continue;
            }
            match task.activity() {
                TrayStatus::CleaningUp => work.cleaning += 1,
                TrayStatus::Updating => work.updating += 1,
                _ => work.scanning += 1,
            }
        }
        text::repository_work_progress(&work)
    }

    /// 전체 작업·저장 작업의 진행 상황 문구를 바꾼다.
    fn set_progress(&self, text: String) {
        *self.progress.borrow_mut() = text;
        self.refresh_progress();
    }

    /// 정리 worker의 진행 상황 문구를 확인 dialog에 보여준다. Clean All이면 메인 창에도 보여준다.
    fn set_cleanup_progress(&self, text: String) {
        if let Some(dialog) = self.cleanup_dialog.borrow().as_ref() {
            dialog.set_progress(text.as_str().into());
        }
        if self.job.borrow().is_some() {
            self.set_progress(text);
        }
    }

    /// tray 메뉴의 "Last result" 문구를 바꾼다.
    fn set_last_result(&self, text: &str) {
        log::info!("last result: {text}");
        self.tray.set_last_result(text.into());
    }

    /// 메인 창 하단 안내 문구를 바꾼다. 빈 문자열이면 숨긴다.
    fn set_notice(&self, text: &str) {
        if !text.is_empty() {
            log::info!("notice: {text}");
        }
        text.clone_into(&mut self.notice.borrow_mut());
        if let Some(view) = self.main_window.borrow().as_ref() {
            view.window.set_notice(text.into());
        }
    }

    /// 모든 저장소를 다루는 `work`를 background에서 실행하고, 끝나면 UI thread에서 `finish`를 호출한다.
    ///
    /// 다른 전체 작업, 저장소 줄 작업, 저장 작업이 있으면 시작하지 않고 `false`를 돌려준다. 확인을
    /// 기다리던 Clean All 계획의 실행은 여기서 시작하므로 Clean All 정리 흐름은 막지 않는다.
    /// `finish`의 두 번째 인자가 `None`이면 worker가 panic했다.
    fn start_job<T: Send + 'static>(
        &self,
        name: &str,
        cancellable: bool,
        activity: TrayStatus,
        work: impl FnOnce(&CancellationToken) -> T + Send + 'static,
        finish: impl FnOnce(&App, Option<T>) + Send + 'static,
    ) -> bool {
        if self.job.borrow().is_some() || self.local_work() {
            log::info!("{name} ignored: another job is running");
            return false;
        }
        self.pause_maintenance();
        let spawned = jobs::spawn(name, work, move |output| {
            deliver_to_ui(move |app| {
                app.finish_job();
                finish(app, output);
                app.after_background_work();
            });
        });
        match spawned {
            Ok(job) => {
                *self.job.borrow_mut() = Some(RunningJob {
                    job,
                    cancellable,
                    activity,
                });
                self.refresh_busy();
                true
            }
            Err(error) => {
                log::error!("failed to start {name}: {error}");
                self.set_notice(&format!("Could not start background work: {error}"));
                self.resume_maintenance();
                false
            }
        }
    }

    /// 끝난 전체 작업을 정리한다. worker는 결과를 넘긴 직후 종료하므로 join은 바로 끝난다.
    fn finish_job(&self) {
        let running = self.job.borrow_mut().take();
        if let Some(running) = running {
            running.job.join();
        }
        self.progress.borrow_mut().clear();
        self.refresh_busy();
    }

    /// 저장소 목록·설정 파일을 바꾸는 `work`를 background에서 실행한다.
    ///
    /// 같은 파일을 겹쳐 쓰지 않도록 저장 작업은 하나만 실행한다. 전체 작업 중이거나 `target`
    /// 저장소에 다른 작업이 있으면 시작하지 않고 `false`를 돌려준다. 다른 저장소의 줄 작업과는
    /// 겹쳐도 된다. 그 worker는 시작할 때 읽은 목록만 쓰고, 결과로 화면 목록을 바꾸지 않는다.
    fn start_store_job<T: Send + 'static>(
        &self,
        name: &str,
        target: Option<RepositoryId>,
        work: impl FnOnce() -> T + Send + 'static,
        finish: impl FnOnce(&App, Option<T>) + Send + 'static,
    ) -> bool {
        if self.exclusive()
            || self.store_job.borrow().is_some()
            || target.is_some_and(|id| self.repository_busy(id))
        {
            log::info!("{name} ignored: another job is using the same data");
            return false;
        }
        self.pause_maintenance();
        let spawned = jobs::spawn(
            name,
            move |_| work(),
            move |output| {
                deliver_to_ui(move |app| {
                    app.finish_store_job();
                    finish(app, output);
                    app.after_background_work();
                });
            },
        );
        match spawned {
            Ok(job) => {
                *self.store_job.borrow_mut() = Some(StoreJob { job, target });
                self.refresh_busy();
                true
            }
            Err(error) => {
                log::error!("failed to start {name}: {error}");
                self.set_notice(&format!("Could not start background work: {error}"));
                self.resume_maintenance();
                false
            }
        }
    }

    /// 끝난 저장 작업을 정리한다.
    fn finish_store_job(&self) {
        let store = self.store_job.borrow_mut().take();
        if let Some(store) = store {
            store.job.join();
        }
        self.progress.borrow_mut().clear();
        self.refresh_busy();
    }

    /// 작업 하나가 끝난 뒤 미뤄 둔 폴더 등록과 주기 timer를 이어 간다.
    fn after_background_work(&self) {
        self.schedule_registration();
        self.resume_maintenance();
    }

    /// 메인 창 Cancel: 진행 중인 전체 작업과 저장소 줄 작업에 모두 취소를 요청한다.
    fn cancel_job(&self) {
        if self.repository_jobs.borrow().has_work() {
            if self.scan_batch.get() {
                self.scan_cancelled.set(true);
            }
            let discarded = self.repository_jobs.borrow_mut().cancel();
            self.release_discarded(discarded);
            if let Some(CleanupOwner::Repository(id)) = self.cleanup_owner.get()
                && self.repository_jobs.borrow().is_running(id)
            {
                self.set_cleanup_progress(String::from(
                    "Cancelling after the running repository finishes…",
                ));
            }
            self.after_repository_jobs_changed();
        }
        let cancelled = self.job.borrow().as_ref().is_some_and(|running| {
            if running.cancellable {
                running.job.cancel();
            }
            running.cancellable
        });
        if cancelled {
            let text = String::from("Cancelling after the running repositories finish…");
            if self.cleanup_owner.get() == Some(CleanupOwner::All) {
                self.set_cleanup_progress(text);
            } else {
                self.set_progress(text);
            }
        }
    }

    /// 확인 dialog Cancel: 진행 중인 정리만 취소한다. 다른 저장소의 작업은 그대로 둔다.
    fn cancel_cleanup(&self) {
        let Some(CleanupOwner::Repository(id)) = self.cleanup_owner.get() else {
            self.cancel_job();
            return;
        };
        let discarded = self.repository_jobs.borrow_mut().cancel_repository(id);
        match discarded {
            Some(task) => {
                self.release_discarded(vec![(id, task)]);
                self.after_repository_jobs_changed();
            }
            None => self.set_cleanup_progress(String::from(
                "Cancelling after the running repository finishes…",
            )),
        }
    }

    /// 시작 시 읽은 설정과 저장소 목록을 반영한다.
    fn finish_load(&self, state: Option<LoadedState>) {
        let Some(state) = state else {
            self.set_status(TrayStatus::Error);
            return;
        };
        match state.settings {
            Ok(settings) => *self.settings.borrow_mut() = settings,
            Err(error) => {
                // 기본값으로 화면은 띄우지만, worker가 파일을 다시 읽으므로 정리 작업은 실행되지 않는다.
                log::error!("failed to load settings: {error}");
                self.set_last_result(&format!("Settings file is invalid: {error}"));
                self.set_status(TrayStatus::Error);
            }
        }
        match state.repositories {
            Ok(configs) => {
                log::info!("loaded {} registered repositories", configs.len());
                self.replace_repositories(configs);
                for entry in self.repositories.borrow_mut().iter_mut() {
                    entry.summary.last_cleanup = state.last_cleanup.get(&entry.config.id).copied();
                }
            }
            Err(error) => {
                log::error!("failed to load repositories: {error}");
                self.set_notice(&format!("Could not read the repository list: {error}"));
                self.set_status(TrayStatus::Error);
            }
        }
        self.configure_maintenance();
        self.refresh_rows();
        let start_minimized = self.settings.borrow().start_minimized;
        if !start_minimized {
            self.open_main_window();
        }
    }

    /// 저장소 목록을 `configs`로 바꾼다. 이미 있던 저장소의 요약은 id로 찾아 유지한다.
    fn replace_repositories(&self, configs: Vec<RepositoryConfig>) {
        let mut entries = self.repositories.borrow_mut();
        let mut previous: HashMap<RepositoryId, RepositorySummary> = entries
            .drain(..)
            .map(|entry| (entry.config.id, entry.summary))
            .collect();
        entries.extend(configs.into_iter().map(|config| RepositoryEntry {
            summary: previous.remove(&config.id).unwrap_or_default(),
            config,
        }));
    }

    /// `id` 저장소의 설정 사본.
    fn find_config(&self, id: RepositoryId) -> Option<RepositoryConfig> {
        self.repositories
            .borrow()
            .iter()
            .find(|entry| entry.config.id == id)
            .map(|entry| entry.config.clone())
    }

    /// `id` 저장소 요약을 `update`로 바꾼다.
    fn update_summary(&self, id: RepositoryId, update: impl FnOnce(&mut RepositorySummary)) {
        if let Some(entry) = self
            .repositories
            .borrow_mut()
            .iter_mut()
            .find(|entry| entry.config.id == id)
        {
            update(&mut entry.summary);
        }
    }

    /// Scan을 background에서 시작한다.
    ///
    /// 저장소 하나를 대상으로 하는 검사와 Scan All은 저장소별 queue에 넣는다. Clean All 전 검사는
    /// 모든 저장소를 다루는 작업이라 다른 작업과 겹치지 않는다. 확인 창이 하나뿐이라 다른 정리
    /// 흐름이 진행 중이면 새 Clean을 시작하지 않고 그 창을 앞으로 가져온다.
    fn start_scan(&self, purpose: ScanPurpose) {
        if purpose.cleans() && self.cleanup_owner.get().is_some() {
            log::info!("{purpose:?} ignored: another cleanup is in progress");
            self.show_existing_cleanup_dialog();
            return;
        }
        match purpose {
            ScanPurpose::ScanAll | ScanPurpose::Scan(_) => self.enqueue_scans(purpose.scope()),
            ScanPurpose::Details(id) => {
                self.request_repository_task(id, RepositoryTask::Details);
            }
            ScanPurpose::Clean(id) => {
                if self.repository_busy(id)
                    || !self.queue_repository_task(id, RepositoryTask::CleanScan)
                {
                    log::info!("{purpose:?} ignored: the repository is busy");
                    return;
                }
                // worker 생성이 바로 실패해도 정리 흐름이 끝나도록 시작 전에 대상을 정한다.
                self.cleanup_owner.set(Some(CleanupOwner::Repository(id)));
                self.set_notice("");
                self.start_ready_repository_jobs();
            }
            ScanPurpose::CleanAll => {
                if self.is_busy() {
                    log::info!("{purpose:?} ignored: another job is running");
                    return;
                }
                let started = self.start_job(
                    "scan",
                    true,
                    TrayStatus::Scanning,
                    move |cancel| {
                        tasks::scan(ScanScope::Enabled, false, cancel, &mut progress_to_ui)
                    },
                    move |app, report| app.finish_scan(purpose, report),
                );
                if started {
                    self.cleanup_owner.set(Some(CleanupOwner::All));
                    self.set_notice("");
                    self.refresh_busy();
                }
            }
        }
    }

    /// 진행 중인 정리 흐름의 확인 창이 있으면 앞으로 가져온다.
    fn show_existing_cleanup_dialog(&self) {
        if let Some(dialog) = self.cleanup_dialog.borrow().as_ref()
            && let Err(error) = dialog.show()
        {
            log::error!("failed to show cleanup dialog: {error}");
        }
    }

    /// 정리 흐름을 끝낸다. 실행 결과를 받았거나, 지울 것이 없거나, 확인 전에 버렸을 때 부른다.
    fn end_cleanup_flow(&self) {
        self.cleanup_owner.set(None);
        self.queued_cleanup.borrow_mut().take();
        self.refresh_busy();
    }

    /// Scan worker 결과를 받는다.
    ///
    /// 화면 목록은 Clean All 검사 결과로만 맞춘다. 저장소 하나의 검사는 다른 저장소의 목록 변경과
    /// 겹칠 수 있어, worker가 시작할 때 읽은 목록으로 덮으면 그 사이 저장한 변경이 화면에서 사라진다.
    fn finish_scan(&self, purpose: ScanPurpose, report: Option<CleanupResult<ScanReport>>) {
        let report = match report {
            Some(Ok(report)) => report,
            Some(Err(error)) => {
                log::error!("scan aborted: {error}");
                self.set_last_result(&format!("Scan failed: {error}"));
                self.set_notice(&format!("Scan failed: {error}"));
                if purpose.cleans() {
                    self.end_cleanup_flow();
                }
                self.set_status(TrayStatus::Error);
                return;
            }
            None => {
                self.set_last_result("Scan stopped by an internal error");
                if purpose.cleans() {
                    self.end_cleanup_flow();
                }
                self.set_status(TrayStatus::Error);
                return;
            }
        };
        if purpose == ScanPurpose::CleanAll {
            self.replace_repositories(report.repositories);
        }
        for summary in report.summaries {
            self.update_summary(summary.repository_id, |entry| {
                entry.base = summary.base;
                entry.outcome = summary.outcome;
                entry.last_scan = Some(report.finished_at);
            });
        }
        self.refresh_rows();

        let status = if report.totals.errors > 0 {
            TrayStatus::Error
        } else {
            TrayStatus::Idle
        };
        let summary = text::scan_summary(report.scanned, &report.totals);
        self.set_last_result(&summary);

        if let ScanPurpose::Details(_) = purpose {
            match report.detail {
                Some(detail) => self.open_detail(&detail),
                None => self.set_notice(&format!("Could not show details: {summary}")),
            }
        }
        if !purpose.cleans() {
            self.set_status(status);
            return;
        }
        let counts = windows::DialogCounts::from(report.totals);
        let confirm = report.confirm_clean_all || matches!(purpose, ScanPurpose::Clean(_));
        // 강제 삭제 후보는 확인 창에서 직접 골라야만 지운다. 확인 없이 실행할 때는 없는 것과 같다.
        let selectable = if confirm {
            selection::selectable_count(&report.pending)
        } else {
            report.totals.removable()
        };
        if selectable == 0 {
            // 사용자가 Clean을 눌렀으니 지울 것이 없다는 것도 창으로 알려준다.
            self.show_cleanup_stage(DialogStage::Done, &summary, &counts, &report.problems);
            self.end_cleanup_flow();
            self.set_status(status);
            return;
        }
        *self.pending.borrow_mut() = Some(report.pending);
        if confirm {
            let heading = if report.totals.removable() == 0 {
                "Nothing is safe to clean automatically"
            } else {
                "Select items to clean up"
            };
            self.show_cleanup_selection(heading, &counts, &report.problems);
            self.set_status(status);
        } else {
            self.start_cleanup();
        }
    }

    /// 확인 창에서 체크한 항목만 계획에 남기고 실행을 시작한다.
    ///
    /// 화면 줄 수와 계획 항목 수가 어긋나면 어떤 항목이 선택됐는지 믿을 수 없으므로 실행하지 않는다.
    fn confirm_cleanup(&self) {
        let Some(checked) = self.cleanup_selection() else {
            return;
        };
        let applied = self
            .pending
            .borrow_mut()
            .as_mut()
            .is_some_and(|pending| selection::apply(pending, &checked));
        if !applied {
            log::error!("cleanup selection does not match the pending plan; nothing was run");
            return;
        }
        let nothing_selected = self
            .pending
            .borrow()
            .as_ref()
            .is_none_or(selection::is_empty);
        if nothing_selected {
            // 버튼이 비활성이라 보통 오지 않는다. 고른 것이 없으면 취소와 같다.
            self.dismiss_cleanup_dialog(true);
            return;
        }
        self.start_cleanup();
    }

    /// 확인을 기다리던 계획을 background에서 실행한다.
    ///
    /// Clean All은 전체 작업으로, 저장소 하나의 정리는 그 저장소의 queue 작업으로 실행한다.
    /// 저장소 하나의 정리는 실행 자리가 날 때까지 기다릴 수 있다.
    fn start_cleanup(&self) {
        let pending = self.pending.borrow_mut().take();
        let Some(pending) = pending else {
            return;
        };
        if let Some(dialog) = self.cleanup_dialog.borrow().as_ref() {
            dialog.set_progress("".into());
            dialog.set_stage(DialogStage::Running);
            // 실행을 시작하면 선택 목록은 더 쓰지 않는다. 결과를 기다리는 동안 들고 있지 않는다.
            dialog.set_items(slint::ModelRc::default());
        }
        let started = match self.cleanup_owner.get() {
            Some(CleanupOwner::Repository(id)) => {
                *self.queued_cleanup.borrow_mut() = Some(pending);
                let queued = self.queue_repository_task(id, RepositoryTask::Cleanup);
                if queued {
                    // worker 생성이 바로 실패하면 이 안에서 결과 단계로 넘어간다.
                    self.start_ready_repository_jobs();
                }
                queued
            }
            _ => self.start_job(
                "cleanup",
                true,
                TrayStatus::CleaningUp,
                move |cancel| tasks::clean(&pending, cancel, &mut cleanup_progress_to_ui),
                App::finish_cleanup,
            ),
        };
        if !started {
            self.set_last_result("Could not start cleanup");
            if let Some(dialog) = self.cleanup_dialog.borrow().as_ref() {
                dialog.set_heading("Could not start cleanup".into());
                dialog.set_stage(DialogStage::Done);
            }
            self.end_cleanup_flow();
            self.set_status(TrayStatus::Error);
        }
    }

    /// Clean worker 결과를 받는다.
    ///
    /// 확인 dialog가 아직 열려 있으면 결과 단계로 바꾸고, 닫혔으면 tray 문구만 바꾼다.
    fn finish_cleanup(&self, report: Option<CleanReport>) {
        self.end_cleanup_flow();
        let has_dialog = self.cleanup_dialog.borrow().is_some();
        let Some(report) = report else {
            let text = "Cleanup stopped by an internal error";
            self.set_last_result(text);
            if has_dialog {
                let counts = windows::DialogCounts::default();
                self.show_cleanup_stage(DialogStage::Done, text, &counts, &[]);
            }
            self.set_status(TrayStatus::Error);
            return;
        };
        for (id, outcome) in report.summaries {
            self.update_summary(id, |summary| {
                summary.outcome = outcome;
                summary.last_cleanup = Some(report.finished_at);
            });
        }
        self.refresh_rows();
        let totals = report.totals;
        let summary = text::cleanup_summary(&totals, report.force_updated, report.cancelled);
        self.set_last_result(&summary);
        if has_dialog {
            let counts = windows::DialogCounts::from(totals).with_updates(report.force_updated);
            self.show_cleanup_stage(DialogStage::Done, &summary, &counts, &report.problems);
        }
        // 오류는 Error, 재검증으로 남긴 항목은 사용자가 확인해 볼 수 있도록 Attention required.
        self.set_status(if totals.errors > 0 {
            TrayStatus::Error
        } else if totals.skipped > 0 {
            TrayStatus::AttentionRequired
        } else {
            TrayStatus::Idle
        });
    }

    /// native 다중 폴더 선택 창을 띄운다. 선택 중에는 같은 창을 다시 열지 않는다.
    ///
    /// 저장소 줄 작업 중에도 열 수 있다. 고른 폴더는 저장 작업이 비면 등록한다.
    fn pick_repository_folder(&self) {
        if self.exclusive() || self.folder_picker_open.replace(true) {
            return;
        }
        self.pause_maintenance();
        self.refresh_busy();
        let spawned = slint::spawn_local(async {
            let folders = rfd::AsyncFileDialog::new()
                .set_title("Add Repositories")
                .pick_folders()
                .await;
            with_app(|app| {
                app.folder_picker_open.set(false);
                app.refresh_busy();
                if let Some(folders) = folders {
                    app.enqueue_repositories(
                        folders
                            .into_iter()
                            .map(|folder| folder.path().to_path_buf()),
                    );
                } else {
                    app.schedule_registration();
                }
                app.resume_maintenance();
            });
        });
        if let Err(error) = spawned {
            self.folder_picker_open.set(false);
            self.refresh_busy();
            log::error!("failed to open folder picker: {error}");
            self.set_notice(
                "Could not open the folder picker. You can drop repository folders here.",
            );
            self.schedule_registration();
            self.resume_maintenance();
        }
    }

    /// 외부 드래그가 창에 들어오거나 나갔을 때 추가 안내를 표시한다.
    fn set_repository_drag_hover(&self, hovering: bool) {
        if let Some(view) = self.main_window.borrow().as_ref() {
            view.window.set_drag_hover(hovering);
        }
    }

    /// 다중 선택과 드롭 경로를 합친다. Git과 파일 시스템 검증은 worker에서만 수행한다.
    fn enqueue_repositories(&self, paths: impl IntoIterator<Item = PathBuf>) {
        self.registration_queue.borrow_mut().extend(paths);
        if self.registration_blocked() && !self.registration_queue.borrow().is_empty() {
            self.set_notice(
                "Repository folders queued. They will be added after the current operation.",
            );
        }
        self.schedule_registration();
    }

    /// 입력이 있을 때만 일회성 timer를 예약해 여러 파일 드롭 이벤트를 한 묶음으로 모은다.
    fn schedule_registration(&self) {
        if self.registration_blocked() || self.registration_queue.borrow().is_empty() {
            return;
        }
        self.registration_timer.start(
            slint::TimerMode::SingleShot,
            Duration::from_millis(100),
            || with_app(App::start_registration),
        );
    }

    /// 대기 경로를 저장 작업으로 넘긴다. 전체 작업이나 다른 저장 작업이 있으면 보관한다.
    ///
    /// 새 저장소만 추가하므로 다른 저장소의 줄 작업과는 겹쳐도 된다.
    fn start_registration(&self) {
        self.registration_queue
            .borrow_mut()
            .start_ready(self.registration_blocked(), |paths| {
                self.start_store_job(
                    "register",
                    None,
                    move || {
                        registration::add_repositories(
                            &tasks::data_dir()?,
                            &paths,
                            &mut progress_to_ui,
                        )
                    },
                    App::finish_registration,
                )
            });
    }

    /// 일괄 등록 요약을 표시하고, 실패한 폴더가 있으면 이유를 상세 창에서 보여준다.
    fn finish_registration(&self, result: Option<CleanupResult<RegistrationReport>>) {
        let report = match result {
            Some(Ok(report)) => report,
            Some(Err(error)) => {
                self.set_notice(&format!("Could not add repositories: {error}"));
                return;
            }
            None => {
                self.set_notice("Repository registration stopped by an internal error.");
                return;
            }
        };
        self.replace_repositories(report.repositories);
        self.refresh_rows();
        let summary = format!(
            "Added {} repositories · {} already registered · {} failed",
            report.added, report.duplicates, report.failed,
        );
        self.set_notice(&summary);
        if report.failed > 0 {
            self.open_detail(&tasks::DetailReport {
                heading: String::from("Repository registration"),
                subheading: summary,
                sections: vec![(
                    "Not added (up to 50 folders)",
                    report
                        .problems
                        .into_iter()
                        .map(|problem| tasks::DetailLine {
                            title: problem.path.display().to_string(),
                            subtitle: problem.message,
                            note: String::new(),
                        })
                        .collect(),
                )],
            });
        }
    }

    /// 저장소 목록 변경을 background에서 저장한다. `from_editor`면 결과를 편집 창에 알린다.
    ///
    /// 바꾸는 저장소에 다른 작업이 있으면 저장하지 않는다. 실행 중인 작업이 시작할 때 읽은 설정과
    /// 화면의 설정이 달라지지 않게 하기 위해서다.
    fn change_repositories(&self, change: RepositoryChange, from_editor: bool) {
        let target = match &change {
            RepositoryChange::Add(_) => None,
            RepositoryChange::Update(config) => Some(config.id),
            RepositoryChange::Remove(id) | RepositoryChange::SetEnabled(id, _) => Some(*id),
        };
        let started = self.start_store_job(
            "repositories",
            target,
            move || tasks::apply_change(change),
            move |app, result| app.finish_change(result, from_editor),
        );
        if !started && from_editor {
            self.set_editor_error(
                "This repository or the repository list is busy. Try again when it finishes.",
            );
        }
    }

    /// 저장소 목록 변경 결과를 반영한다.
    fn finish_change(
        &self,
        result: Option<Result<Vec<RepositoryConfig>, ChangeError>>,
        from_editor: bool,
    ) {
        let message = match result {
            Some(Ok(configs)) => {
                self.replace_repositories(configs);
                self.refresh_rows();
                self.set_notice("");
                if from_editor {
                    hide_and_release(|app| &app.editor);
                }
                return;
            }
            Some(Err(error)) => error.to_string(),
            None => String::from("internal error"),
        };
        log::warn!("repository change failed: {message}");
        if from_editor {
            self.set_editor_error(&format!("Could not save: {message}"));
        } else {
            self.set_notice(&format!("Could not update repositories: {message}"));
        }
    }

    /// 저장소 폴더를 Finder/Explorer(`terminal`이 `false`) 또는 terminal로 연다.
    fn open_repository_path(&self, id: RepositoryId, terminal: bool) {
        let Some(config) = self.find_config(id) else {
            return;
        };
        let opened = if terminal {
            crate::platform::shell_open::open_terminal(&config.path)
        } else {
            crate::platform::shell_open::open_folder(&config.path)
        };
        if let Err(error) = opened {
            self.set_notice(&format!("Could not open {}: {error}", config.name));
        }
    }

    /// 설정 저장을 background에서 시작한다. 성공하면 설정 사본을 바꾸고 설정 창을 닫는다.
    fn save_settings(&self, settings: AppSettings) {
        let apply_autostart = self.settings.borrow().start_at_login != settings.start_at_login;
        // 실행 중인 저장소 작업은 시작할 때 읽은 설정을 그대로 쓰고, 다음 작업부터 새 설정을 읽는다.
        let started = self.start_store_job(
            "settings",
            None,
            move || tasks::save_settings(&settings, apply_autostart).map(|()| settings),
            |app, result| match result {
                Some(Ok(settings)) => {
                    let interval_changed = app.settings.borrow().maintenance_interval_minutes
                        != settings.maintenance_interval_minutes;
                    *app.settings.borrow_mut() = settings;
                    if interval_changed {
                        app.configure_maintenance();
                    }
                    hide_and_release(|app| &app.settings_window);
                }
                Some(Err(error)) => app.set_settings_error(&format!("Could not save: {error}")),
                None => app.set_settings_error("Could not save: internal error"),
            },
        );
        if !started {
            self.set_settings_error("Another job is running. Try again when it finishes.");
        }
    }

    /// 앱을 종료한다. 실행 중인 작업에는 취소를 요청하고, 확인 대기 중인 계획은 버린다.
    fn quit(&self) {
        self.maintenance_timer.stop();
        // 아직 시작하지 않은 작업은 버린다. 결과를 보여줄 창도 곧 사라지므로 뒷정리하지 않는다.
        self.repository_jobs.borrow_mut().cancel();
        if let Some(running) = self.job.borrow().as_ref() {
            running.job.cancel();
        }
        self.pending.borrow_mut().take();
        self.queued_cleanup.borrow_mut().take();
        if let Err(error) = slint::quit_event_loop() {
            log::error!("failed to quit event loop: {error}");
        }
    }

    /// 사용자가 저장한 간격을 적용한다. 꺼져 있으면 timer를 남기지 않는다.
    fn configure_maintenance(&self) {
        self.maintenance_timer.stop();
        self.schedule.borrow_mut().configure(
            self.settings
                .borrow()
                .maintenance_interval_minutes
                .map(MaintenanceInterval::duration),
        );
        self.resume_maintenance();
    }

    /// 다른 작업을 시작하기 전에 남은 시간을 보관하고 OS timer를 멈춘다.
    fn pause_maintenance(&self) {
        self.maintenance_timer.stop();
        self.schedule.borrow_mut().pause(Instant::now());
    }

    /// 작업과 확인 대기가 모두 끝나면 남은 시간부터 재개한다. polling은 하지 않는다.
    fn resume_maintenance(&self) {
        if self.is_busy() || self.folder_picker_open.get() {
            return;
        }
        let delay = self.schedule.borrow_mut().resume(Instant::now());
        if let Some(delay) = delay {
            self.maintenance_timer
                .start(slint::TimerMode::SingleShot, delay, || {
                    with_app(|app| {
                        app.schedule.borrow_mut().fired();
                        app.start_maintenance(MaintenanceMode::Clean);
                    });
                });
        }
    }

    /// enabled 저장소 전체의 수동 최신화(Update All) 또는 미리 동의한 주기 최신화·정리를 하나의
    /// worker에서 실행한다. 저장소 하나의 최신화는 저장소별 queue에서 실행한다.
    fn start_maintenance(&self, mode: MaintenanceMode) {
        if self.is_busy() {
            return;
        }
        let manual = mode != MaintenanceMode::Clean;
        let started = self.start_job(
            "update",
            true,
            TrayStatus::Updating,
            move |cancel| {
                maintenance::run(
                    &tasks::data_dir()?,
                    ScanScope::Enabled,
                    mode,
                    cancel,
                    &mut progress_to_ui,
                )
            },
            move |app, report| app.finish_maintenance(report, manual, ScanScope::Enabled),
        );
        if started {
            self.set_notice("");
        }
    }

    /// Update & Clean을 시작한다. `id`가 없으면 enabled 저장소 전체, 있으면 그 저장소 하나다.
    ///
    /// 최신화 뒤 다시 검사한 계획을 확인 창으로 보여주므로 정리 흐름 하나를 차지한다. 다른 정리 흐름이
    /// 진행 중이면 시작하지 않고 그 창을 앞으로 가져온다. 전체 대상은 Clean All처럼 다른 작업이 없을
    /// 때만 시작한다.
    fn start_update_review(&self, id: Option<RepositoryId>) {
        if self.cleanup_owner.get().is_some() {
            log::info!("update and clean ignored: another cleanup is in progress");
            self.show_existing_cleanup_dialog();
            return;
        }
        if let Some(id) = id {
            if self.repository_busy(id)
                || !self.queue_repository_task(id, RepositoryTask::UpdateReview)
            {
                log::info!("update and clean ignored: the repository is busy");
                return;
            }
            // worker 생성이 바로 실패해도 정리 흐름이 끝나도록 시작 전에 대상을 정한다.
            self.cleanup_owner.set(Some(CleanupOwner::Repository(id)));
            self.set_notice("");
            self.start_ready_repository_jobs();
            return;
        }
        if self.is_busy() {
            log::info!("update and clean ignored: another job is running");
            return;
        }
        let started = self.start_job(
            "update-review",
            true,
            TrayStatus::Updating,
            move |cancel| {
                maintenance::run(
                    &tasks::data_dir()?,
                    ScanScope::Enabled,
                    MaintenanceMode::Review,
                    cancel,
                    &mut progress_to_ui,
                )
            },
            move |app, report| app.finish_update_review(report, ScanScope::Enabled),
        );
        if started {
            self.cleanup_owner.set(Some(CleanupOwner::All));
            self.set_notice("");
            self.refresh_busy();
        }
    }

    /// Update & Clean의 최신화·재검사 결과를 받아 확인 창을 띄운다.
    ///
    /// 고를 것이 없으면 결과 단계로 바로 보여주고 정리 흐름을 끝낸다. 실패하면 흐름을 끝내고 tray에
    /// 오류를 남긴다.
    pub(super) fn finish_update_review(
        &self,
        report: Option<CleanupResult<maintenance::MaintenanceReport>>,
        scope: ScanScope,
    ) {
        let report = match report {
            Some(Ok(report)) => report,
            Some(Err(error)) => {
                self.set_last_result(&format!("Update failed: {error}"));
                self.set_notice(&format!("Update failed: {error}"));
                self.end_cleanup_flow();
                self.set_status(TrayStatus::Error);
                return;
            }
            None => {
                self.set_last_result("Update stopped by an internal error");
                self.end_cleanup_flow();
                self.set_status(TrayStatus::Error);
                return;
            }
        };
        let summary = self.apply_update_report(&report, scope);
        let status = if report.review_totals.errors > 0 {
            TrayStatus::Error
        } else {
            TrayStatus::Idle
        };
        let counts = windows::DialogCounts::from(report.review_totals);
        let pending = report.review.filter(|_| !report.cancelled);
        let selectable = pending.as_ref().map_or(0, selection::selectable_count);
        if selectable == 0 {
            self.show_cleanup_stage(DialogStage::Done, &summary, &counts, &report.problems);
            self.end_cleanup_flow();
            self.set_status(status);
            return;
        }
        *self.pending.borrow_mut() = pending;
        self.show_cleanup_selection(
            "Select items to clean up and update",
            &counts,
            &report.problems,
        );
        self.set_status(status);
    }

    /// 최신화 결과를 저장소 줄 요약에 반영하고 tray 문구를 만든다.
    ///
    /// 화면 목록은 전체 최신화 결과로만 맞춘다. 저장소 하나의 최신화는 다른 저장소의 목록 변경과
    /// 겹칠 수 있기 때문이다 ([`App::finish_scan`]과 같은 이유).
    fn apply_update_report(
        &self,
        report: &maintenance::MaintenanceReport,
        scope: ScanScope,
    ) -> String {
        if scope == ScanScope::Enabled {
            self.replace_repositories(report.repositories.clone());
        }
        for (id, outcome) in &report.summaries {
            self.update_summary(*id, |summary| summary.outcome = outcome.clone());
        }
        self.refresh_rows();
        let mut summary = format!(
            "Updated {} branches · {} skipped · {} errors",
            report.updated, report.skipped, report.errors
        );
        if report.cancelled {
            summary.push_str(" (cancelled)");
        }
        self.set_last_result(&summary);
        self.set_notice(&summary);
        summary
    }

    /// 최신화 결과와 주기 정리 결과를 목록·tray에 반영한다. 자동 실행은 창을 만들지 않는다.
    ///
    /// 화면 목록은 전체 최신화 결과로만 맞춘다. 저장소 하나의 최신화는 다른 저장소의 목록 변경과
    /// 겹칠 수 있기 때문이다 ([`App::finish_scan`]과 같은 이유).
    fn finish_maintenance(
        &self,
        report: Option<CleanupResult<maintenance::MaintenanceReport>>,
        show_detail: bool,
        scope: ScanScope,
    ) {
        let report = match report {
            Some(Ok(report)) => report,
            Some(Err(error)) => {
                self.set_last_result(&format!("Update failed: {error}"));
                self.set_notice(&format!("Update failed: {error}"));
                self.set_status(TrayStatus::Error);
                return;
            }
            None => {
                self.set_last_result("Update stopped by an internal error");
                self.set_status(TrayStatus::Error);
                return;
            }
        };
        // 변경 때문에 갱신하지 못한 worktree는 확인 창에서 골라 Force Update할 수 있다. 다른 정리 흐름이
        // 확인 창을 쓰고 있으면 상세 화면의 건너뛴 목록으로만 알린다.
        if show_detail && report.review.is_some() && self.cleanup_owner.get().is_none() {
            self.offer_force_update(report, scope);
            return;
        }
        if scope == ScanScope::Enabled {
            self.replace_repositories(report.repositories);
        }
        for (id, outcome) in report.summaries {
            self.update_summary(id, |summary| summary.outcome = outcome);
        }
        let mut errors = report.errors;
        let mut skipped = report.skipped;
        let mut summary = format!(
            "Updated {} branches · {} skipped · {} errors",
            report.updated, skipped, errors
        );
        let mut problems = report.problems;
        if let Some(cleanup) = report.cleanup {
            errors += cleanup.totals.errors;
            skipped += cleanup.totals.skipped;
            summary.push_str(" · ");
            summary.push_str(&text::cleanup_summary(
                &cleanup.totals,
                cleanup.force_updated,
                cleanup.cancelled,
            ));
            for (id, outcome) in cleanup.summaries {
                self.update_summary(id, |entry| {
                    entry.outcome = outcome;
                    entry.last_cleanup = Some(cleanup.finished_at);
                });
            }
            problems.extend(
                cleanup
                    .problems
                    .into_iter()
                    .take(50_usize.saturating_sub(problems.len())),
            );
        }
        if report.cancelled {
            summary.push_str(" (cancelled)");
        }
        self.set_last_result(&summary);
        self.set_notice(&summary);
        if show_detail && !problems.is_empty() {
            self.open_detail(&tasks::DetailReport {
                heading: String::from("Fetch and update"),
                subheading: summary,
                sections: vec![(
                    "Skipped and errors (up to 50)",
                    problems
                        .into_iter()
                        .map(|message| tasks::DetailLine {
                            title: message,
                            subtitle: String::new(),
                            note: String::new(),
                        })
                        .collect(),
                )],
            });
        }
        self.refresh_rows();
        self.set_status(if errors > 0 {
            TrayStatus::Error
        } else if skipped > 0 {
            TrayStatus::AttentionRequired
        } else {
            TrayStatus::Idle
        });
    }

    /// Update로 갱신하지 못한 dirty worktree를 확인 창에 보여준다. 체크한 것만 변경을 버리고 갱신한다.
    ///
    /// 확인 창이 하나뿐이라 정리 흐름 하나를 차지한다. 전체 최신화면 Clean All처럼, 저장소 하나면 그
    /// 저장소의 Clean처럼 다룬다.
    fn offer_force_update(&self, report: maintenance::MaintenanceReport, scope: ScanScope) {
        let summary = self.apply_update_report(&report, scope);
        let owner = match scope {
            ScanScope::Enabled => CleanupOwner::All,
            ScanScope::Only(id) => CleanupOwner::Repository(id),
        };
        self.cleanup_owner.set(Some(owner));
        // 전체 작업은 끝나면서 주기 timer를 재개했을 수 있다. 확인을 기다리는 동안에는 멈춘다.
        self.pause_maintenance();
        *self.pending.borrow_mut() = report.review;
        let counts = windows::DialogCounts::from(report.review_totals);
        self.show_cleanup_selection(
            &format!("{summary}. Select worktrees to discard changes and update"),
            &counts,
            &report.problems,
        );
        self.refresh_busy();
        self.set_status(TrayStatus::AttentionRequired);
    }

    /// 저장소별 작업 상태를 포함한 화면 행을 만든다.
    ///
    /// 작업이 있는 줄은 마지막 결과 대신 지금 하는 일을 보여주고, 그 줄의 작업 버튼을 막는다.
    fn repository_rows(&self) -> Vec<RepositoryRowData> {
        let entries = self.repositories.borrow();
        let queue = self.repository_jobs.borrow();
        let owner = self.cleanup_owner.get();
        let saving = self
            .store_job
            .borrow()
            .as_ref()
            .and_then(|store| store.target);
        let mut rows = crate::ui::models::repository_rows(&entries, tasks::now_secs());
        for (row, entry) in rows.iter_mut().zip(entries.iter()) {
            let id = entry.config.id;
            let label = if let Some(task) = queue.task(id) {
                Some(task.label(queue.is_running(id)))
            } else if owner == Some(CleanupOwner::Repository(id)) {
                // 검사가 끝나 확인 창의 선택을 기다리는 중이다.
                Some("Waiting for confirmation")
            } else if saving == Some(id) {
                Some("Saving…")
            } else {
                None
            };
            row.busy = label.is_some();
            if let Some(label) = label {
                row.status = label.into();
            }
        }
        rows
    }

    /// 메인 창 목록을 현재 저장소 상태로 맞춘다. 창이 닫혀 있으면 아무것도 하지 않는다.
    fn refresh_rows(&self) {
        if let Some(view) = self.main_window.borrow().as_ref() {
            let rows = self.repository_rows();
            crate::ui::models::sync_rows(&view.rows, rows);
        }
    }
}

/// `slot`의 창 instance를 다음 event loop 회차에 drop한다.
///
/// close callback 안에서 자기 자신을 drop하지 않도록 미룬다. drop 중 callback이 다시 들어와도
/// `RefCell` borrow와 겹치지 않도록 먼저 꺼낸 뒤 drop한다.
fn release_later<T: 'static>(slot: fn(&App) -> &RefCell<Option<T>>) {
    slint::Timer::single_shot(Duration::ZERO, move || {
        with_app(|app| {
            let window = slot(app).borrow_mut().take();
            if window.is_some() {
                log::debug!("window released");
            }
            drop(window);
        });
    });
}

/// 창을 숨기고 instance를 다음 회차에 drop한다. 창 안의 Close/Cancel 버튼에서 쓴다.
///
/// slot에 창 자체가 아니라 창을 담은 구조체가 들어 있을 수 있어 [`AsWindow`]로 꺼낸다.
fn hide_and_release<T: AsWindow + 'static>(slot: fn(&App) -> &RefCell<Option<T>>) {
    with_app(|app| {
        if let Some(holder) = slot(app).borrow().as_ref()
            && let Err(error) = holder.window().hide()
        {
            log::error!("failed to hide window: {error}");
        }
    });
    release_later(slot);
}

/// slot에 들어 있는 값에서 Slint 창을 꺼낸다.
trait AsWindow {
    /// 창의 [`slint::Window`].
    fn window(&self) -> &slint::Window;
}

/// Slint component는 그 자체가 창이다.
impl<T: ComponentHandle> AsWindow for T {
    /// [`ComponentHandle::window`]와 같다.
    fn window(&self) -> &slint::Window {
        ComponentHandle::window(self)
    }
}

/// 편집 창 slot은 창과 대상 저장소를 함께 담는다.
impl AsWindow for EditorView {
    /// 편집 창의 [`slint::Window`].
    fn window(&self) -> &slint::Window {
        ComponentHandle::window(&self.window)
    }
}
