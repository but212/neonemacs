# neonemacs

개인적으로 쓰기 위해 만든 경량 터미널 텍스트 에디터입니다.

Emacs 키 바인딩과 명령 흐름을 따르되 Elisp 에뮬레이션 없이 동작하며, 외부 지원이나 범용 배포보다는 개인 작업 환경에 맞춰 유지·개선하는 것을 목적으로 합니다.

## 특징

- **Functional Core / Imperative Shell**: `crates/neonemacs-core` (`#![no_std]` + `alloc`)의 순수 상태 전이와 `src/shell`의 터미널·파일·프로세스 I/O를 분리했습니다.
- **Unicode / CJK 폭 처리**: 한글, CJK 전각 문자, 결합 문자 등의 터미널 표시 폭을 계산해 정렬을 유지합니다.
- **Zero-Overhead 원자적 영속화 (Registore)**: 사전 쓰기 로그(WAL)나 중간 힙 복사 없이 `Doc` 슬라이스를 임시 파일에 단일 패스(`1x` 순차 스트리밍)로 기록한 뒤 `sync_data`와 `rename`으로 원자적 교체를 수행합니다.
- **크래시 복구 백업 (Recovery)**: 수정된 버퍼를 유휴 상태(기본 5초)에서 `XDG_STATE_HOME`(또는 `HOME` / `USERPROFILE` 기준 `.local/state`) 아래 `neonemacs/recovery/`에 원자적 `.rec` 파일로 자동 백업하며, 저장·삭제·정상 종료 시 백업 파일을 정리합니다.
- **Lua 5.4 설정**: 샌드박스된 내장 Lua 런타임(`init.lua`)으로 키맵과 설정을 구성합니다.

## 빌드 및 실행

Rust `1.88` 이상(Edition 2024)이 필요합니다.

```sh
cargo build --release
```

실행 및 CLI 옵션:

```text
Usage: neonemacs [OPTION] [+LINE] [FILE]...

  -v, --version  print the version and exit
  -h, --help     print this help and exit
  --             treat the following arguments as files
  +LINE FILE     open FILE at LINE
```

## 설정

`XDG_CONFIG_HOME` (또는 `HOME` / `USERPROFILE`) 기준 설정 디렉터리의 `neonemacs/init.lua`를 읽어 적용합니다. 설정 파일이 없거나 오류가 나더라도 기본 번들 설정으로 실행됩니다.

## 테스트 및 검사

```sh
cargo fmt --check
cargo clippy --all-targets --all-features --locked -- -D warnings
cargo test --locked -- --skip performance::
cargo test --locked --release --test core_suite performance::
```

### Windows에서 Docker로 Linux 테스트 실행

Docker Desktop을 Linux 컨테이너 모드로 켠 뒤, 저장소 루트에서 **Git Bash**로 실행합니다. 아래 명령은 디렉터리 교체 시 복구 백업을 보호하는 Unix 전용 회귀 테스트를 실행합니다.

```bash
MSYS_NO_PATHCONV=1 docker run --rm \
  --user 65534:65534 \
  --mount "type=bind,source=$(pwd -W),target=/src,readonly" \
  --workdir /src \
  -e CARGO_HOME=/tmp/cargo \
  -e CARGO_TARGET_DIR=/tmp/target \
  rust:1-bookworm \
  cargo test --locked --lib \
  shell::recovery::tests::directory_replacement_does_not_redirect_the_worker_or_probe \
  -- --exact
```

`MSYS_NO_PATHCONV=1`은 Git Bash가 컨테이너 경로를 Windows 경로로 변환하지 않게 합니다. 권한 검사가 루트 권한의 영향을 받지 않도록 일반 사용자로 실행하며, 소스는 읽기 전용으로 연결합니다.

Linux에서 전체 워크스페이스 테스트를 실행하려면 위 명령의 `cargo test`부터 끝까지를 `cargo test --workspace --all-features --locked`로 바꿉니다.

## 문서

- [도메인 컨텍스트 및 아키텍처](docs/context.md)
- [Weave Tree 명세](docs/weave_tree_spec.md)

## 라이선스

`MIT OR Apache-2.0` ([LICENSE-MIT](LICENSE-MIT), [LICENSE-APACHE](LICENSE-APACHE))
