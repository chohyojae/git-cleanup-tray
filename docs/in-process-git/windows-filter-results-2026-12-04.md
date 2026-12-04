<!-- SPDX-License-Identifier: GPL-3.0-only -->

# Windows의 LFS filter 설정과 gix 조회 범위

작성: 2026-12-04. Windows 11 x64, Git 2.56.1.windows.1, `gix` 0.90.0.

## 문제

Git for Windows는 설치할 때 Git LFS를 기본으로 켜고 system 설정(`C:/Program Files/Git/etc/gitconfig`)에 `filter.lfs.clean`·`smudge`·`process`·`required`를 넣습니다. `git lfs install`을 한 번이라도 실행했다면 global 설정에도 같은 값이 들어갑니다.

기존 `GixRead::command_reason`은 `filter` 섹션이 하나라도 있으면 저장소 조회 전체를 Git 명령으로 넘겼습니다. 그래서 대부분의 Windows 장비에서 앱이 gix 조회를 전혀 쓰지 않았고, `GIT_CLEANUP_TEST_READS=gix`로 돌리는 테스트도 이 장비에서는 실제로 Git 명령 경로를 검증하고 있었습니다.

이 장비에 등록된 13개 저장소 중 `.gitattributes`·`info/attributes`에서 `filter=`를 쓰는 저장소는 없습니다. system attributes(`C:/Program Files/Git/etc/gitattributes`)에도 `diff=astextplain`만 있습니다. 설정만 있고 실제로는 쓰이지 않는 filter 때문에 전체가 Git 명령으로 넘어간 것입니다.

## 측정

실제 저장소에서 `CleanupPlanner::scan`(원격 질의 끔)과 메인 워크트리의 `worktree::is_clean`을 release 빌드로 각각 15회 실행한 p50입니다. 준비 실행 2회는 제외했습니다. 두 저장소 모두 연결 워크트리가 없어서 Scan에는 파일 상태 검사가 들어가지 않습니다.

| 저장소 | 조건 | Scan p50 | Scan Git 실행 | `is_clean` p50 | `is_clean` Git 실행 |
|---|---|---:|---:|---:|---:|
| 저장소 A (추적 파일 12,239개) | 수정 전, 사용자 설정 그대로 | 2,097.8ms | 6 | 545.7ms | 1 |
| | 수정 전, system·global 설정 격리 | 33.6ms | 0 | 156.6ms | 0 |
| | **수정 후, 사용자 설정 그대로** | **24.1ms** | **0** | 324.3ms | 1 |
| | 참고: Git 명령만 사용 | 1,158.0~2,337.1ms | 6 | 275.8~556.2ms | 1 |
| 저장소 B (추적 파일 2,823개) | 수정 전, 사용자 설정 그대로 | 1,237.2ms | 6 | 283.9ms | 1 |
| | 수정 전, system·global 설정 격리 | 32.0ms | 0 | 99.9ms | 0 |
| | **수정 후, 사용자 설정 그대로** | **16.8ms** | **0** | 251.5ms | 1 |
| | 참고: Git 명령만 사용 | 1,159.5~1,326.0ms | 6 | 242.2~289.8ms | 1 |

Git 명령 방식은 실행할 때마다 1.2~2.3초로 차이가 컸습니다. 이 장비에서는 `git.exe` 실행 한 번에 200~350ms가 걸렸습니다. gix 방식은 실행 시점과 관계없이 17~34ms였습니다.

측정에 쓴 임시 예제는 커밋하지 않았습니다. 임시 저장소로 재현하려면 [scan_benchmark](../../examples/scan_benchmark.rs)를 system·global 설정을 격리하거나 격리하지 않은 상태로 각각 실행합니다.

## 검토한 방법

1. **그대로 둔다.** Windows 기본 설치 장비에서는 gix 조회를 쓰지 않습니다.
2. **filter 설정이 있으면 파일 상태 검사만 Git 명령으로 처리한다 (선택).** filter driver는 추적 파일을 인덱스와 비교할 때 내용을 변환하는 데만 쓰입니다. ref 목록, 병합 여부, 조상 관계, 워크트리 목록·잠금, upstream 설정은 파일 내용을 읽지 않으므로 filter와 무관합니다.
3. **2에 더해 실제 attributes가 driver를 참조할 때만 Git 명령으로 넘긴다.** 연결 워크트리마다 `is_clean`이 약 546ms → 157ms로 줄지만, 인덱스의 `.gitattributes`, `info/attributes`, `core.attributesFile`, system attributes를 모두 찾아야 하고 macro attribute나 ignore된 `.gitattributes`까지 Git과 같게 판정해야 합니다. 판정이 하나라도 어긋나면 dirty 워크트리를 clean으로 볼 수 있어서 이번에는 하지 않았습니다.
4. **gix의 filter driver 실행이 Git과 같은지 검증하고 gix로 처리한다.** `gix-filter`는 driver 실행과 long-running process 방식을 구현하지만 `required` 실패, driver 오류, LFS pointer 처리가 Git과 같은지 확인하려면 `git-lfs`가 설치된 테스트 환경이 필요합니다.

## 결정

2번을 적용했습니다(2026-12-04 사용자 결정). `filter.<driver>.*` 설정이 있으면 [InProcessGitRunner](../../src/git/in_process.rs)가 gix 저장소를 그대로 쓰되 `is_clean`만 `git status`로 처리합니다. 판정이 Git과 같다는 것을 보장할 수 있는 범위만 gix로 옮겼고, 권한·손상 오류를 숨기지 않는 기존 동작은 바뀌지 않습니다.

- 연결 워크트리가 없는 저장소의 Scan은 Git 실행 0회입니다.
- 연결 워크트리가 있으면 워크트리마다 `git status`를 한 번 실행합니다. 정리 직전 재검사와 최신화 전 메인 워크트리 검사도 같습니다.
- 3번은 연결 워크트리가 많은 저장소에서 `is_clean` 시간이 문제가 될 때 다시 검토합니다.

## 테스트

- [tests/in_process.rs](../../tests/in_process.rs): `filter.lfs.*` 설정이 없는 저장소는 Scan이 Git 실행 없이 끝나고, 설정이 있는 저장소는 `status`만 Git으로 실행하며 계획과 clean·dirty·staged·untracked 판정이 Git 명령 조회와 같습니다.
- `GIT_CLEANUP_TEST_READS=gix`로 실행하는 정리·기준 브랜치·안전·경합·최신화 테스트는 `GIT_CONFIG_NOSYSTEM`과 `GIT_CONFIG_GLOBAL`이 없으면 실패합니다. 장비 설정에 따라 검증하는 경로가 바뀌지 않게 하려는 것입니다. 실행 명령은 [전환 계획](migration-plan.md#검증과-재현)에 있습니다. 이 장비에서 격리한 상태로 42개 모두 통과했습니다.
