// SPDX-License-Identifier: GPL-3.0-only

//! 프로토타입: `gix` + `ureq` fetch와 `git fetch`의 결과·시간을 비교한다.
//!
//! 사용자 저장소는 건드리지 않는다. 임시 폴더에 빈 저장소 두 개를 만들고, 하나는 `gix` fetch로,
//! 하나는 `git fetch`로 같은 원격의 `refs/heads/*`를 `refs/remotes/origin/*`로 받은 뒤 ref가
//! 같은지 비교한다. 앱의 최신화와 같은 refspec을 쓰고 tag는 받지 않는다.
//!
//! ```text
//! cargo run --release --example fetch_prototype -- <원격 URL> [반복 횟수] [gix pack.threads]
//! ```

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use git_cleanup_tray::git::http::UreqHttp;
use git_cleanup_tray::git::runner::{GitRunner, ProcessGitRunner};
use gix::remote::Direction;
use gix::remote::fetch::Tags;
use gix::remote::ref_map::Options as RefMapOptions;
use gix::url::Scheme;
use gix_transport::Protocol;
use gix_transport::client::blocking_io::http::connect_http;

/// 앱의 최신화(`git::sync`)와 같은 fetch refspec.
const REFSPEC: &str = "+refs/heads/*:refs/remotes/origin/*";

/// ref 이름 → object ID.
type RefMap = BTreeMap<String, String>;

/// 인자를 읽어 비교를 실행하고 결과를 출력한다.
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let url = args
        .next()
        .ok_or("usage: fetch_prototype <remote url> [repetitions] [gix pack.threads]")?;
    let repetitions: usize = args.next().map_or(Ok(3), |value| value.parse())?;
    // gix의 pack 인덱싱 thread 수. 없으면 Git 설정 기본값(CPU 수)을 따른다.
    let pack_threads: Option<usize> = args.next().map(|value| value.parse()).transpose()?;

    let mut library_times = Vec::with_capacity(repetitions);
    let mut command_times = Vec::with_capacity(repetitions);
    let mut library_noop_times = Vec::with_capacity(repetitions);
    let mut command_noop_times = Vec::with_capacity(repetitions);
    for round in 1..=repetitions {
        let temp = tempfile::Builder::new()
            .prefix("fetch 프로토타입 ")
            .tempdir()?;
        let library_dir = temp.path().join("gix 저장소");
        let command_dir = temp.path().join("git 저장소");

        // 저장소 생성은 측정에서 뺀다. 앱은 이미 있는 저장소를 fetch한다.
        gix::init(&library_dir)?;
        if let Some(threads) = pack_threads {
            let threads = threads.to_string();
            run(
                &ProcessGitRunner::new(),
                &library_dir,
                &["config", "pack.threads", &threads],
            )?;
        }
        std::fs::create_dir_all(&command_dir)?;
        run(&ProcessGitRunner::new(), &command_dir, &["init", "--quiet"])?;

        let started = Instant::now();
        let library_refs = fetch_with_gix(&library_dir, &url)?;
        library_times.push(started.elapsed());

        let started = Instant::now();
        let command_refs = fetch_with_git(&command_dir, &url)?;
        command_times.push(started.elapsed());

        // 이미 최신인 상태의 fetch. 주기 최신화에서 가장 흔한 경우다.
        let started = Instant::now();
        fetch_with_gix(&library_dir, &url)?;
        library_noop_times.push(started.elapsed());
        let started = Instant::now();
        fetch_with_git(&command_dir, &url)?;
        command_noop_times.push(started.elapsed());

        println!(
            "round {round}: gix {:?} ({} refs), git {:?} ({} refs), same refs: {}",
            library_times[round - 1],
            library_refs.len(),
            command_times[round - 1],
            command_refs.len(),
            library_refs == command_refs,
        );
        if library_refs != command_refs {
            print_difference(&library_refs, &command_refs);
            return Err("gix and git fetched different refs".into());
        }
    }
    println!(
        "median first fetch: gix {:?}, git {:?}",
        median(&mut library_times),
        median(&mut command_times)
    );
    println!(
        "median up-to-date fetch: gix {:?}, git {:?}",
        median(&mut library_noop_times),
        median(&mut command_noop_times)
    );
    Ok(())
}

/// 이미 만든 저장소에 `gix` + [`UreqHttp`]로 fetch한 뒤 `refs/remotes/origin/*`를 읽는다.
///
/// Git 설정의 credential helper·프록시·`http.*` 설정은 `gix`가 읽어 transport에 넘긴다.
fn fetch_with_gix(dir: &Path, url: &str) -> Result<RefMap, Box<dyn std::error::Error>> {
    let repo = gix::open(dir)?;
    let remote = repo
        .remote_at(url)?
        .with_refspecs([REFSPEC], Direction::Fetch)?
        .with_fetch_tags(Tags::None);
    let fetch_url = remote
        .url(Direction::Fetch)
        .ok_or("remote has no fetch url")?
        .clone();
    let interrupt = AtomicBool::new(false);
    if matches!(fetch_url.scheme, Scheme::Http | Scheme::Https) {
        let transport = connect_http(UreqHttp::default(), fetch_url, Protocol::V2, false);
        remote
            .to_connection_with_transport(transport)
            .prepare_fetch(gix::progress::Discard, RefMapOptions::default())?
            .receive(gix::progress::Discard, &interrupt)?;
    } else {
        // ssh는 `gix`가 `ssh` 실행 파일을 띄운다. HTTP 백엔드와 관계없다.
        remote
            .connect(Direction::Fetch)?
            .prepare_fetch(gix::progress::Discard, RefMapOptions::default())?
            .receive(gix::progress::Discard, &interrupt)?;
    }

    // 같은 경로를 다시 열어 fetch가 실제로 디스크에 쓴 ref만 읽는다.
    let repo = gix::open(dir)?;
    let mut refs = RefMap::new();
    for reference in repo.references()?.prefixed("refs/remotes/origin/")? {
        let mut reference = reference?;
        let id = reference.peel_to_id()?;
        refs.insert(reference.name().as_bstr().to_string(), id.to_string());
    }
    Ok(refs)
}

/// 이미 만든 저장소에 앱의 최신화와 같은 인자로 `git fetch`한 뒤 ref를 읽는다.
fn fetch_with_git(dir: &Path, url: &str) -> Result<RefMap, Box<dyn std::error::Error>> {
    let git = ProcessGitRunner::new();
    run(
        &git,
        dir,
        &[
            "fetch",
            "--no-tags",
            "--no-prune",
            "--no-recurse-submodules",
            "--no-write-fetch-head",
            "--no-auto-maintenance",
            "--quiet",
            "--",
            url,
            REFSPEC,
        ],
    )?;
    let output = run(
        &git,
        dir,
        &[
            "for-each-ref",
            "--format=%(refname) %(objectname)",
            "refs/remotes/origin/",
        ],
    )?;
    Ok(output
        .lines()
        .filter_map(|line| line.split_once(' '))
        .map(|(name, id)| (name.to_owned(), id.to_owned()))
        .collect())
}

/// Git 명령을 실행하고 성공하면 stdout을 돌려준다.
fn run(
    git: &ProcessGitRunner,
    dir: &Path,
    args: &[&str],
) -> Result<String, Box<dyn std::error::Error>> {
    let args: Vec<&OsStr> = args.iter().map(OsStr::new).collect();
    let output = git.run(dir, &args)?;
    if !output.success() {
        return Err(format!("git failed: {}", output.stderr_lossy()).into());
    }
    Ok(output.stdout_lossy().into_owned())
}

/// 두 결과의 차이를 출력한다.
fn print_difference(library_refs: &RefMap, command_refs: &RefMap) {
    for (name, id) in library_refs {
        if command_refs.get(name) != Some(id) {
            println!("  gix only or different: {name} {id}");
        }
    }
    for (name, id) in command_refs {
        if library_refs.get(name) != Some(id) {
            println!("  git only or different: {name} {id}");
        }
    }
}

/// 측정값의 중앙값. 빈 목록이면 0.
fn median(times: &mut [Duration]) -> Duration {
    times.sort_unstable();
    times.get(times.len() / 2).copied().unwrap_or_default()
}
