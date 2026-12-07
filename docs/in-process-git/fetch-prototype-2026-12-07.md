<!-- SPDX-License-Identifier: GPL-3.0-only -->

# gix + ureq fetch 프로토타입

작성: 2026-12-07. Windows 11 x64, CPU 8개, Git 2.56.1.windows.1, `gix` 0.90.0, `ureq` 3.6.0.

최신화의 `git fetch`를 gix로 바꿀 수 있는지 확인하려고 만든 프로토타입입니다. **앱의 최신화 경로는 바꾸지 않았습니다.** [src/git/http.rs](../../src/git/http.rs)와 [examples/fetch_prototype.rs](../../examples/fetch_prototype.rs)만 추가했고, 앱은 지금처럼 Git 명령으로 fetch합니다.

## 왜 ureq인가

gix에서 HTTPS fetch를 하려면 HTTP 백엔드가 필요합니다. Rust 표준 라이브러리에는 TLS와 HTTP client가 없어서 직접 만들 수 없습니다. gix가 기본으로 제공하는 백엔드는 두 가지입니다.

| 백엔드 | 문제 |
|---|---|
| `curl` | libcurl C 빌드가 필요하고 Windows x64·ARM64, macOS 세 타깃에서 각각 빌드해야 합니다 |
| `reqwest` | blocking client가 내부에 tokio runtime thread를 띄웁니다. 의존성도 hyper·h2·tokio까지 늘어납니다 |

`gix-transport`는 HTTP 동작을 `Http` trait(`get`, `post`, 설정 전달)으로 분리해 두었고, gix에는 직접 만든 transport를 넘기는 `Remote::to_connection_with_transport`가 있습니다. 그래서 백엔드 없는 `http-client` feature만 켜고, 동기 방식인 `ureq`로 trait을 구현했습니다.

| crate | 최근 release | 최근 다운로드 | 비고 |
|---|---|---|---|
| `ureq` 3.6.0 | 2026-12-05 | 약 1억 | 동기 방식, tokio 없음. TLS는 native-tls(Windows schannel, macOS Security.framework) |
| `reqwest` 0.13.5 | 2026-09-08 | 약 3억 | 내부 tokio runtime |
| `curl` 0.4.51 | 2026-10-08 | 약 680만 | libcurl C 빌드 |

TLS는 OS 인증서 저장소를 쓰도록 native-tls를 골랐습니다. 사설 인증서를 OS가 신뢰하면 그대로 통과합니다. `win-system-proxy`로 Windows 시스템 프록시도 읽습니다. 추가된 crate의 라이선스는 모두 MIT 또는 Apache-2.0입니다. `openssl` 계열은 Cargo.lock에만 있고 Windows·macOS에서는 빌드되지 않습니다.

## 어댑터 구조

`reqwest` 백엔드는 POST 본문을 스트리밍하려고 요청마다 worker thread와 pipe를 씁니다. fetch의 POST 본문은 want/have 협상이라 메모리에 충분히 들어가므로, 본문을 버퍼에 모았다가 호출자가 응답 헤더를 처음 읽을 때 요청을 보냅니다. 그래서 추가 thread가 없습니다. 주석과 테스트를 빼면 약 300줄입니다.

- 401은 `PermissionDenied` + `AuthenticationRequired`로 넘겨 gix가 credential helper를 부르고 다시 요청하게 합니다.
- 리다이렉트는 Git 규칙대로 직접 따라갑니다. `http.followRedirects` 기본값(첫 요청만), https→http 거부, 다른 서버로 넘어갈 때 저장소 경로 뒷부분 일치, `http.extraHeader`가 있으면 거부.
- 반영한 설정: `http.proxy`(비어 있으면 끔), `http.connectTimeout`, `http.sslVerify`, `http.extraHeader`, user agent.
- 아직 반영하지 않은 설정: `http.noProxy`, `http.sslCAInfo`, `http.lowSpeedLimit`·`lowSpeedTime`, `http.sslVersion`, `http.version`, 프록시 인증.

## 측정

임시 폴더에 빈 저장소 두 개를 만들어 하나는 gix로, 하나는 앱 최신화와 같은 인자의 `git fetch`로 `+refs/heads/*:refs/remotes/origin/*`를 받고 ref를 비교했습니다. 저장소 생성은 시간에서 뺐습니다. 사용자 저장소는 건드리지 않습니다. `git` 시간에는 `git.exe`와 하위 프로세스 실행 비용이 들어 있고, 앱의 최신화도 같은 비용을 냅니다.

| 원격 | 방식 | 반복 | 처음 fetch p50 (gix / git) | 이미 최신인 fetch p50 (gix / git) | ref 일치 |
|---|---|---:|---|---|---|
| octocat/Hello-World (공개) | HTTPS | 3 | 0.74s / 2.82s | - | 일치 |
| rust-lang/log (공개) | HTTPS | 3 | 1.08s / 2.89s | 0.48s / 1.81s | 일치 |
| BurntSushi/ripgrep (공개) | HTTPS | 3 | 2.34s / 4.58s | 0.50s / 2.02s | 일치 |
| 비공개 저장소 1 | HTTPS + credential helper | 1 | 8.73s / 9.74s | 3.10s / 3.82s | 일치 |
| 비공개 저장소 2 | SSH | 1 | **85.7s / 70.3s** | 2.43s / 3.17s | 일치 |

비공개 저장소 1은 인증 없이 요청하면 401이 오는 저장소라 401 → credential helper → 재요청 흐름까지 확인했습니다. 반복 횟수가 적고 네트워크 상태에 따라 차이가 커서 시간은 대략적인 값입니다. 비공개 저장소 2의 `git fetch`만 해도 61~84s로 달랐습니다.

바이너리 크기는 같은 예제에서 gix fetch 경로를 뺀 빌드와 비교해 약 2.0MB 늘었습니다(2.62 → 4.54MiB, release·fat LTO·strip). 현재 앱 release 바이너리는 17.3MiB입니다.

## `parallel` feature

큰 저장소의 첫 fetch가 gix에서 더 느린 원인이 pack 인덱싱의 thread 수라고 보고, gix 내부 병렬화(`parallel`)를 켜서 다시 측정했습니다.

**fetch**: 첫 fetch가 빨라지지 않았습니다. 비공개 저장소 2는 `pack.threads` 기본값(8)에서 93.0s, 2에서 94.5s였습니다(끈 상태 85.7s). ripgrep은 2.61s로 끈 상태와 비슷했습니다. 그래서 thread 수는 원인이 아닙니다. 전송 쪽인지 다른 단계인지는 확인하지 못했습니다.

**Scan**: `scan_benchmark`로 동시 실행 4개, gix 조회, 반복 20회(준비 3회)를 측정했습니다. system·global Git 설정은 격리했습니다. thread와 Private 메모리는 10ms마다 표본을 뜬 값입니다.

| 구성 | p50 (끔 → 켬) | 최대 thread | 작업 후 thread | 최대 Private |
|---|---|---|---|---|
| small | 91.5 → 82.0ms | 5 → 5 | 1 → 1 | 6.1 → 6.0MiB |
| refs | 1,141.9·537.8 → 435.9·652.4ms | 6 → 6·5 | 1·2 → 1 | 13.1 → 13.3MiB |
| worktrees | 319.7 → 310.6ms | **5 → 17** | 1 → 1 | 7.2 → 8.9MiB |

refs는 같은 조건에서도 두 번 측정한 값이 크게 달라 차이로 보지 않았습니다. 켰을 때도 Scan 결과는 Git 명령 조회와 같았습니다. worktrees에서는 파일 상태 검사가 HEAD·인덱스 비교와 untracked 파일 순회를 별도 thread로 돌려 thread가 늘었습니다. 이 thread는 `thread_limit`로 막을 수 없고 작업이 끝나면 회수됩니다.

시간 이득이 없고 thread와 메모리만 늘어서 **`parallel`은 끈 상태를 유지합니다.**

## 확인된 점

1. **측정 장비에 등록된 저장소 원격은 대부분 SSH입니다**. SSH에서는 gix가 `ssh` 실행 파일을 띄우므로 HTTP 백엔드와 관계가 없습니다. 이 측정 환경에서는 PATH에 Git for Windows의 `ssh.exe`가 먼저 있었지만, 로그인 때 자동 시작된 앱은 Windows 내장 OpenSSH를 쓸 가능성이 높습니다. 두 ssh는 agent가 달라 키를 찾지 못할 수 있어 실제 앱에서 확인해야 합니다.
2. **HTTPS 인증에는 Git 설치가 여전히 필요합니다.** Git for Windows 기본값 `credential.helper=manager`를 gix도 `git credential-manager`로 실행합니다.
3. **이미 최신인 fetch는 gix가 빨랐습니다.** 주기 최신화에서 가장 흔한 경우입니다. 큰 저장소의 첫 fetch는 gix가 느렸고 원인은 확인하지 못했습니다.
4. 추가 thread와 tokio가 없습니다. fetch 동안 만들어지는 thread는 gix가 SSH용으로 띄우는 `ssh` 프로세스뿐입니다.

## 아직 확인하지 않은 것

- fetch 중 메모리
- macOS, Windows ARM64
- 프록시를 거치는 환경
- 큰 저장소 첫 fetch가 느린 원인

## 재현

```text
cargo run --release --example fetch_prototype -- <원격 URL> [반복 횟수] [gix pack.threads]
```

URL이 `http(s)://`이면 이 문서의 `ureq` 어댑터를, 그 밖에는 gix 기본 transport(SSH는 `ssh` 실행 파일)를 씁니다. 사용자의 Git 설정(credential helper, 프록시)을 그대로 읽습니다.
