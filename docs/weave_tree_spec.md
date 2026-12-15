# 기술 명세서: Weave Tree

> `Weave Tree`는 **요약된 불변 슬라이스 B-Tree(`Doc`)**와 **구조적 치환(`Replace`)**을 코어로 삼는 임베딩 가능 순수 함수형 텍스트 엔진이다.
>
> **설계 원칙:** 코어 내부는 트리 구조(`Doc`) 위에서 평탄화 없이 동작하며, 순차 바이트 스트림(`&[u8]`) 변환은 입·출력 경계에만 격리한다.

---

## 1. 개요 (Overview)

호스트 입력(`&[u8]` 또는 `Replace`)은 단위 경계 정합과 `split`/`join`을 거쳐 새 `Doc`(`SliceTree`)과 역연산 `Replace { insert: Doc }`(Undo 스택 저장)로 전이하며, 파일 저장 직렬화는 `Doc`의 `try_for_each_slice` 제로카피 스트리밍으로 출력한다.

### 1.1. 호스트 에디터 통합 경계 (Host vs `Doc`)

`Doc`은 바이트·라인 요약과 단위 경계 무결성만 책임진다. 줄바꿈(`Lf`/`Crlf`), Undo 스택, 커서/마크/뷰포트(`point`, `mark`, `top`), 더티/에폭(epoch), 디스크 I/O는 **호스트**가 소유한다.

* **경계 스냅 및 앵커 재정렬:** 무오류(infallible) 편집을 원하면 호스트가 `Doc::replace`/`Doc::apply` 전 `floor_boundary`/`ceil_boundary`로 `offset`·`offset + delete_len`을 `0..=total_bytes()` 유효 `Unit` 경계에 스냅한다(유효 경계면 불변). 코어 검증 위임 시 실패하면 `(Self, DocError)`로 원본 `Doc` 소유권을 회수한다. `D-01` 재병합(`k_left > 0 || k_right > 0`) 시 앵커가 새 UTF-8 문자 내부에 놓일 수 있으므로 전이 직후 커서·마크·뷰포트를 `floor_boundary`/`ceil_boundary`로 재정렬한다(문자 단위 이동은 엄격 `<`/`>`인 `prev_boundary`/`next_boundary` 사용).
* **UTF-8·라인 경계:** ① `D-01`은 RFC 3629 UTF-8만 `Unit::Char`, overlong·서로게이트·불완전 바이트는 `Unit::Raw`로 보존한다. ② `prev_boundary(0)`·`floor_boundary(0)`은 `0`을 반환한다. ③ `line_to_offset`은 `OutOfBounds`를 반환하므로 1-based `goto-line` 클램핑은 `D-03`(`doc.total_lines() >= 1`) 아래 `n.saturating_sub(1).min(doc.total_lines() - 1)`을 사용한다.
* **Undo 스택 연동:** 호스트는 `Doc::apply`/`Doc::replace`가 반환하는 역연산 `Replace`와 논리 편집 범위(`EditSpan`)를 `RecordedEdit`으로 함께 저장한다.
  * **Undo 바이트 예산:** 역패치 삽입부가 `CHUNK_CAP`(4 KiB) 이하인 경우, 백킹 바이트가 `CHUNK_CAP`을 초과하면 저장 전에 필요한 바이트만 복사한다. 각 편집은 논리 편집 크기(`removed + inserted`)와 역패치가 유지하는 백킹 바이트 수 중 큰 값으로 `Config.undo_limit`에 반영한다. 백킹 바이트 수는 슬라이스 범위가 아닌 백킹 버퍼 전체 길이(`Vec::len()`)를 슬라이스마다 합산한다. 공유 버퍼도 중복 계산하지만 미사용 용량(`capacity() - len()`)은 포함하지 않는다.
  * **연속 입력 그룹화:** 연속 `self-insert`는 `Replace`를 제자리 병합하지 않고 `amalgamating-undo-limit` 한도 내에서 동일 `Group`에 개별 `RecordedEdit`으로 누적한다.

---

## 2. 데이터 모델 (Data Model)

코어는 `std::io`에 의존하지 않으며 공개 편집 API는 값을 소유권으로 전달한다. 내부 헬퍼는 작업 중인 로컬 상태를 `&mut`로 빌릴 수 있으나 가변 참조를 반환하거나 필드에 보관하지 않는다.

### 2.1. 핵심 타입 및 B-Tree 상수 (Rust)

```rust
use core::ops::Range;
use triomphe::Arc;

/// B-Tree 노드 팬아웃 및 슬라이스 크기 상수 (H2에서 검토)
const MAX_FANOUT: usize = 32;
const MIN_FANOUT: usize = MAX_FANOUT / 2;
pub const CHUNK_CAP: usize = 4096;
/// 단일 ByteSlice 최대 크기 (line_to_offset O(N) 스캔 및 백킹 버퍼 장기 점유 방지)
pub const MAX_SLICE_BYTES: usize = 16 * 1024;

/// 텍스트의 논리적 최소 단위 (비-UTF-8 바이트는 Unit::Raw로 보존)
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unit {
    Char(char),
    Raw(u8),
}

/// 불변 슬라이스 리프 조각 (단일 백킹 할당; 비교는 try_for_each_slice 또는 Eq 사용)
#[derive(Clone, Debug)]
pub(crate) struct ByteSlice {
    buf: Arc<Vec<u8>>,                         // 최대 MAX_SLICE_BYTES 단위 독립 할당 (H1 Arc::get_mut 지원)
    line_breaks: u16,                          // buf[start..end] 내 '\n' 개수
    start: u16,                                // 항상 start < end
    end: u16,
}

/// 서브트리 요약 메타데이터
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Summary {
    pub(crate) bytes: usize,
    pub(crate) backing_bytes: usize,
    pub(crate) line_breaks: usize,
}

/// 내부 노드 및 루트의 자식 참조 + 인라인 요약 (단일 진실 원천)
#[derive(Clone, Debug)]
pub(crate) struct ChildEntry {
    node: Arc<SliceNode>,
    summary: Summary,                          // 외부 모듈에는 summary()로 복사본만 제공
}

/// 요약된 불변 슬라이스 B-Tree 노드 (ChildEntry가 요약을 소유)
#[derive(Clone, Debug)]
enum SliceNode {
    Internal(Vec<ChildEntry>),
    Leaf(Vec<ByteSlice>),
}

/// 순수 값 전달 기반 통합 문서 코어 (neonemacs-core에서 Doc = WeaveTree 별칭)
/// 청크 경계와 무관하게 total_bytes() 및 바이트 스트림 동등성을 비교하는 수동 PartialEq/Eq 구현.
/// 메서드 내부 지역 커서 루프로 순회하며, 동일 바이트 오프셋에서 Arc::ptr_eq(&a.node, &b.node)인 서브트리는 O(1) 스킵.
#[derive(Clone, Debug, Default)]
pub struct WeaveTree {
    pub(crate) root: Option<ChildEntry>,
}
```

### 2.2. 연산 및 오류 타입

```rust
/// 코어 입력 및 Undo 역연산 공용 구조적 치환 연산
/// (순수 삽입: delete_len == 0, 순수 삭제: insert.total_bytes() == 0)
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Replace {
    pub offset: usize,
    pub delete_len: usize,
    pub insert: WeaveTree,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DocError {
    /// 유효 Unit 경계 중간 분할 시도 (D-01)
    InvalidBoundary { offset: usize },
    /// 바이트 오프셋/범위 또는 라인 인덱스가 문서 범위를 벗어남
    OutOfBounds { offset: usize, len: usize, total: usize },
    /// 편집 결과가 문서 바이트 길이의 상한(`usize::MAX - 1`)을 초과함
    DocumentTooLarge,
}
```

---

## 3. 핵심 불변식 (Invariants)

모든 `Doc` 연산 전후 아래 불변식을 만족해야 한다(`weave_tree_proptest.rs` 내 `assert_invariants()` 명시 호출로 검증).

| ID | 불변식 | 요구조건 (Contract) |
| :--- | :--- | :--- |
| **D-01** | **단위 경계 및 정규 UTF-8 무결성** | 모든 `ByteSlice` 양 끝(`range`)과 분할·삽입·삭제·질의 구간은 유효 `Unit` 경계여야 하며(위반 시 `DocError::InvalidBoundary`, 단일 `Unit`은 `ByteSlice` 경계를 넘지 않음), RFC 3629 UTF-8만 `Unit::Char`로 인정한다(그 외 `Unit::Raw(u8)`). 편집 후 경계 인접 `Unit::Raw`(최대 3B)가 유효 UTF-8을 형성한 채 방치되거나(`k_left`/`k_right` 재병합 필수) 이음새를 쪼개는 부분 병합은 금지된다. |
| **D-02** | **트리 균형·팬아웃 및 청크 상한** | ① 모든 리프는 동일 깊이. ② 원소 수는 비루트 `[MIN_FANOUT, MAX_FANOUT]`, 루트 `Leaf` `1..=MAX_FANOUT`, 루트 `Internal` `2..=MAX_FANOUT`, 빈 문서는 `doc.root == None`. ③ 모든 `ByteSlice`는 `1 <= range.len() <= MAX_SLICE_BYTES`. |
| **D-03** | **요약 메타데이터 정합성** | `ByteSlice.line_breaks`는 `count_line_breaks(&buf[range])`와 일치하고 `ChildEntry.summary.(bytes, line_breaks)`는 하위 서브트리 합과 일치한다. `backing_bytes`는 서브트리의 각 슬라이스에 대해 `buf.len()`을 더한 포화 합이다. `total_bytes`·`total_lines`는 `root`의 `(bytes, 1 + line_breaks)`과 같다(빈 문서: `0`, `1`). |
| **D-04** | **연산 가역성 및 상태 비의존성** | 성공한 `apply`/`replace`가 반환한 `inv: Replace`를 `next_doc.apply(inv)`에 적용하면 반드시 성공해 원문과 `doc' == doc`을 복원한다. `Replace`는 논리 오프셋과 불변 `Doc`만 보유해 트리 재구조화 후 댕글링 참조가 없다. |
| **D-05** | **관측적 순수성 및 코어 격리** | `Doc`은 `std::io`를 사용하지 않는다. 공개 시그니처, 트레이트 선언과 구현, 반환 타입, 타입 별칭, 필드에 `&mut`를 두지 않되(`I-12`), 내부 함수와 고유 메서드의 매개변수는 콜백이나 누산기 등 로컬 상태를 가변 대여할 수 있다. `H1`의 `Arc::get_mut` 최적화도 공유 스냅샷의 관측 동작을 바꾸지 않아야 한다. |

---

## 4. 핵심 알고리즘 (Operation Algorithms)

### 4.1. 텍스트 치환 (`Doc::apply`, `Doc::replace`)

`Doc::replace(self, offset, delete_len, insert: &[u8])`는 순차 바이트 입력을 수용하는 경계 어댑터이며, `Doc::apply(self, edit: Replace)`와 동일한 구조적 전이 엔진을 공유한다(`replace`는 불필요한 선행 트리 할당 없이 `insert: &[u8]`를 직접 청킹해 5단계로 합류).

1. `offset.checked_add(delete_len)` 오버플로우 또는 `offset + delete_len > doc.total_bytes()`면 `(self, DocError::OutOfBounds)`, 유효 `Unit` 경계(`D-01`)가 아니면 `(self, DocError::InvalidBoundary)`로 원본 소유권을 반환한다.
2. `delete_len == 0 && insert_total_bytes == 0`이면 조기 반환(`Replace { offset, delete_len: 0, insert: Doc::default() }`).
3. **단위 경계 이음새 사전 검사 (`D-01`):** 트리 변형 전 삽입부와 우측 잔존부의 머리를 각각 최대 3B 읽는다. 이음새 오른쪽이 UTF-8 연속 바이트로 시작할 때만 왼쪽 꼬리를 최대 3B 읽고, 가장 가까운 비연속 바이트부터 디코딩한다. 유효 문자가 이음새를 가로지르면 그 문자에 포함된 바이트만 재병합한다(모두 `>= 0x80`이므로 `line_breaks` 불변).
   * `insert_total_bytes <= 2`이면 이미 읽은 머리가 삽입 전체이므로 말미를 다시 읽지 않는다. `좌측 꼬리 + insert 전체 + 우측 머리`에서 두 이음새를 검사한다. 한 문자가 양쪽을 가로지르면 `insert` 전체를 흡수하고 한 번만 병합한다. 순수 삭제는 두 이음새가 같은 위치에 놓이는 경우다.
   * 삽입이 3B 이상이면 한 문자가 두 이음새를 모두 가로지를 수 없다. `좌측 꼬리 + insert 선두`, `insert 말미 + 우측 머리`를 독립적으로 검사하며, 우측 머리가 연속 바이트로 시작할 때만 삽입 말미를 읽는다.
   * `apply`에서 흡수된 `insert` 양단은 `split`으로 절단하고, 재병합 문자(경계당 최대 4B)는 5단계 조각으로 합류시킨다.
4. **`split` 분할 및 구조적 원문 회수:** 단일 패스 스파인 누적 기반 최악 $O(\log P)$ `split(doc, pos) -> (Doc, Doc)`로 `[offset - k_left, offset + delete_len + k_right)`를 떼어낸다. 이음새 병합이 없으면 두 번 분할한 결과를 그대로 역연산 삽입부에 사용한다. 병합이 있으면 원래 편집 양 끝에서도 분할하고 `join`으로 다시 합친다. 서로 다른 백킹의 작은 조각은 복사 병합할 수 있지만, 같은 백킹의 연속 구간은 원래 백킹을 유지한다. Undo 저장 전 소형 역패치 압축은 호스트가 맡는다(§1.1). 어느 경우에도 전체 구간을 평탄화하지 않는다.
5. **삽입 트리 구성:** `apply`는 이미 `D-01`·`D-02`를 만족하는 `edit.insert: Doc`을 그대로 사용하며(이음새 재병합 시에만 경계 4B 조각을 `join`), `replace`는 `insert: &[u8]`를 `MAX_SLICE_BYTES` 이하 유효 `Unit` 경계로 분할해 독립 백킹 할당을 가진 리프로 구성한다.
6. **`join` 재결합 및 팬아웃 복원 (`D-02`):** `join(left, join(mid, right))`로 재결합한다. 경계의 동일 버퍼 연속 구간(`Arc::ptr_eq && a.range.end == b.range.start`, 합 `<= MAX_SLICE_BYTES`)은 $O(1)$ 병합하고, 그 외 합 `<= CHUNK_CAP`이면 복사해 병합한다. 병합 시 양쪽 경계 리프를 결합하는 경로에서 슬라이스 두 개를 하나로 합치고, 올라오면서 각 레벨의 원소를 1개 노드에 담거나 `MAX_FANOUT`을 넘으면 2개로 재분배한다. 경계 경로 밖의 서브트리는 공유한다.
   * *필수 `proptest` 검증:* 임의 높이(1~4), 비대칭 높이 차이, `split` 직후 소규모 루트(`1..MIN_FANOUT` 리프, 2-자식 `Internal`), 비정규 UTF-8 3단 재병합(`k_left + insert + k_right`), `D-04` 역연산 왕복, 상이 청크 분할 간 `PartialEq` 동등성.
7. **역연산 `Replace` 경계 보정 (`D-01`, `D-04`):** `offset: offset - k_left`, `delete_len: original_insert_bytes + k_left + k_right`, `insert: 4단계에서 떼어낸 원문 트리`를 반환한다. 병합이 없으면 `k_left == k_right == 0`이므로 논리 편집 범위와 같다.

### 4.2. 좌표 변환 (`line_to_offset`, `offset_to_line`)

* **`line_to_offset(line)`:** `line >= doc.total_lines()`면 `OutOfBounds`, 빈 문서 `line == 0`은 `0`. `ChildEntry.summary.line_breaks` 누적으로 $O(\log P)$ 하강 후 리프 `ByteSlice`(`<= MAX_SLICE_BYTES`) 내부만 스캔(말미 `\n`이면 마지막 빈 줄은 `total_bytes()`).
* **`offset_to_line(offset)`:** `offset > doc.total_bytes()`면 `OutOfBounds`, 비경계면 `InvalidBoundary`. $O(\log P)$ 하강하며 이전 `ChildEntry.summary.line_breaks`와 리프 내 `offset`까지 `\n` 수를 합산한다.

### 4.3. 양방향 제로카피 스트리밍 순회 (`try_for_each_slice`, `try_for_each_slice_rev`)

`range.start > range.end || range.end > doc.total_bytes()`면 `OutOfBounds`, 양 끝이 `Unit` 경계가 아니면 `InvalidBoundary`. 빈 범위(`offset..offset`)는 `f` 0회 호출 후 `Ok(ControlFlow::Continue(()))`. 제로카피와 조기 종료를 위해 `ControlFlow<B>` 기반 내부 순회로 `&buf.slice[sub_range]`를 제로카피 전달하며 `ControlFlow::Break(b)` 시 즉시 중단한다. 파일 저장 직렬화, 뷰포트 렌더링·폭 계산, 정·역방향 검색(경계 걸침은 최소 오버랩 버퍼 유지) 모두 이 메커니즘을 사용한다.

---

## 5. 입·출력 경계 직렬화 및 내부 단편화

파일 저장은 `try_for_each_slice(doc, 0..total_bytes, ...)`로 제로카피 스트리밍한다.

* **일괄 로드 (`Doc::from_bytes(bytes: &[u8]) -> Self`):** 정규화된 바이트에 대해 빈 입력은 `root: None`, 비어 있지 않으면 `MAX_SLICE_BYTES` 이하 유효 `Unit` 경계로 분할·할당 후 `MAX_FANOUT` 상향식 빌더로 $O(N)$ 구성한다(2개 이상 노드 중 마지막 노드가 `MIN_FANOUT` 미만이면 직전 형제와 `[MIN_FANOUT, MAX_FANOUT]` 범위로 재분배).
* **스트리밍 로드:** `EolStreamDecoder::try_push_chunk`와 `try_finish`로 CRLF 정규화 및 문서 구성을 수행한다. 버퍼·슬라이스·노드 할당 실패는 셸의 파일 읽기 오류로 전달되며 부분 문서는 노출하지 않는다.
* **내부 단편화:** `join`은 인접 슬라이스를 §4.1의 조건에 따라 병합한다. 삭제 후 남은 슬라이스는 병합할 이웃이 없으면 원래 백킹 전체를 계속 참조할 수 있다. 예를 들어 16 KiB 슬라이스에서 마지막 1B만 남기면 역연산을 버려도 문서가 16 KiB 백킹을 유지한다.

---

## 6. 인터페이스 명세 (Core API)

```rust
impl WeaveTree {
    /// 바이트 스트림 입력 경계 (빈 입력: root: None, 대용량: MAX_SLICE_BYTES 단위 독립 백킹 할당)
    pub fn from_bytes(bytes: &[u8]) -> Self;

    /// 구조적 순수 전이: WeaveTree 소비 후 새 트리와 역연산 Replace 반환 (실패 시 원본과 DocError 반환)
    pub fn apply(self, edit: Replace) -> Result<(Self, Replace), (Self, DocError)>;

    /// 순차 바이트 편집 경계 어댑터 (사전 트리 할당 없이 &[u8] 전달; 실패 시 원본 반환)
    pub fn replace(self, offset: usize, delete_len: usize, insert: &[u8]) -> Result<(Self, Replace), (Self, DocError)>;

    /// 최악 O(log P) CoW 부분 문서 추출 (OutOfBounds / InvalidBoundary)
    pub fn slice(&self, range: Range<usize>) -> Result<Self, DocError>;

    /// 라인 수 및 좌표 변환 (OutOfBounds / InvalidBoundary)
    pub fn total_lines(&self) -> usize;
    pub fn line_to_offset(&self, line: usize) -> Result<usize, DocError>;
    pub fn offset_to_line(&self, offset: usize) -> Result<usize, DocError>;

    /// 지정 범위 순/역방향 제로카피 스트리밍 출력 경계 (OutOfBounds / InvalidBoundary; D-05 준수)
    pub fn try_for_each_slice<B>(
        &self,
        range: Range<usize>,
        f: impl FnMut(&[u8]) -> core::ops::ControlFlow<B>,
    ) -> Result<core::ops::ControlFlow<B>, DocError>;
    pub fn try_for_each_slice_rev<B>(
        &self,
        range: Range<usize>,
        f: impl FnMut(&[u8]) -> core::ops::ControlFlow<B>,
    ) -> Result<core::ops::ControlFlow<B>, DocError>;
    pub fn try_for_each_unit<B>(
        &self,
        range: Range<usize>,
        f: impl FnMut(usize, Unit, usize) -> core::ops::ControlFlow<B>,
    ) -> Result<core::ops::ControlFlow<B>, DocError>;
    pub fn try_for_each_unit_rev<B>(
        &self,
        range: Range<usize>,
        f: impl FnMut(usize, Unit, usize) -> core::ops::ControlFlow<B>,
    ) -> Result<core::ops::ControlFlow<B>, DocError>;

    /// 단위 경계 스냅·이동 및 단발 디코딩 (D-01에 의해 단일 Unit은 ByteSlice 경계를 넘지 않아 단일 슬라이스 내부만 디코딩)
    /// - floor_boundary: total_bytes() 클램프 후 offset 이하 최대 유효 Unit 경계 (멱등)
    /// - ceil_boundary: offset >= total_bytes()면 total_bytes(), 아니면 offset 이상 최소 유효 Unit 경계 (멱등)
    /// - prev_boundary: total_bytes() 클램프 후 0이면 0, 아니면 offset 미만 최대 경계 (후진 이동)
    /// - next_boundary: offset >= total_bytes()면 total_bytes(), 아니면 offset 초과 최소 경계 (전진 이동)
    /// - decode_at: offset >= total_bytes() 또는 비경계면 None (표준 UTF-8만 Char, 그 외 Raw)
    pub fn floor_boundary(&self, offset: usize) -> usize;
    pub fn ceil_boundary(&self, offset: usize) -> usize;
    pub fn prev_boundary(&self, offset: usize) -> usize;
    pub fn next_boundary(&self, offset: usize) -> usize;
    pub fn decode_at(&self, offset: usize) -> Option<(Unit, usize)>;

    /// 원시 바이트·총량·경계 질의
    pub fn byte_at(&self, offset: usize) -> Option<u8>;
    /// 원시 오프셋을 포함하는 저장 슬라이스의 시작 위치와 빌린 바이트; EOF 이상은 None.
    pub fn byte_slice_at(&self, offset: usize) -> Option<(usize, &[u8])>;
    pub fn total_bytes(&self) -> usize;
    pub fn backing_bytes(&self) -> usize;
    pub fn is_boundary(&self, offset: usize) -> bool;
    pub fn has_same_root(&self, other: &Self) -> bool;
}

/// 16 KiB `ByteSlice` 단위로 문서를 점진적으로 구축하는 상향식 빌더
impl WeaveTreeBuilder {
    pub fn new() -> Self;
    pub fn push_bytes(self, bytes: &[u8]) -> Self;
    pub fn try_push_bytes(self, bytes: &[u8]) -> Result<Self, AllocError>;
    pub fn finish(self) -> WeaveTree;
    pub fn try_finish(self) -> Result<WeaveTree, AllocError>;
}
```

---

## 7. 가설 검증 결과 (Hypotheses & Benchmarks)

* **`H1` (순수 CoW 기준선 vs `Arc::get_mut` 내부 최적화 — 검증 완료):** `Arc<Vec<u8>>` 전환 및 `strong_count == 1` 말단 정렬(`buf.truncate(slice.end)` 후 `slice.end + insert.len() <= MAX_SLICE_BYTES`) 제자리 확장 + 스택 이음새 분석을 도입해 `criterion` 벤치마크(`crates/weave-tree/benches/weave_tree_bench.rs`)로 실측 검증하였다.
  * *실측 결과:* 100 KiB 16연속 타이핑 **47.71 µs → 3.97 µs**(-92% 이상, 첫 분할 1.92 µs + 후속 제자리 확장 ~0.14 µs/자), 스크립트 3,000회 연속 삽입 **254.9 µs**(~85 ns/회), 삭제 후 재입력 **3.32 µs**, `Doc::clone()` 스냅샷 유지 중 편집 **1.83 µs**, 1 MiB 원거리 4점프 편집 **23.43 µs**, 64 KiB 붙여넣기 **11.99 µs**.
* **`H2` (`CHUNK_CAP`, `MAX_SLICE_BYTES`, 팬아웃 — 과거 실측):** 현재 Criterion 타깃은 고정 입력에서 회귀를 비교하며, 아래 상수별 스윕과 슬라이스 말단 스캔은 재현하지 않는다. `MAX_SLICE_BYTES = 16` KiB, `CHUNK_CAP = 4` KiB, `MIN_FANOUT = 16`, `MAX_FANOUT = 32`에서 1 MiB `line_to_offset` **8.82 ns**, `offset_to_line` **29.52 ns**. 최악 조건(`memchr` 슬라이스 말단 스캔) 스윕: 4 KiB **213 ns**, 16 KiB **811 ns**, 64 KiB **3.27 µs**(`16 KiB`가 1 µs 미만 상한과 트리 깊이 균형을 만족). `CHUNK_CAP` CoW 이음새 병합 할당·복사 비용 스윕: 256 B **136.5 ns**, 1 KiB **3.11 µs**, 4 KiB **190.5 ns**로, 단편화 억제와 병합 비용 측면에서 `4 KiB`를 채택했다.

---

## 8. 구현 현황 (Implementation Status)

* **구현 위치:** `crates/weave-tree/src/` (`lib.rs`, `utf8.rs`, `tree.rs`), `crates/neonemacs-core/src/lib.rs`에서 `Doc`, `DocBuilder`, `Replace`, `Unit`, `DocError` 및 공개 자유 함수(`unit_char`, `line_at`, `line_start`, `line_end`, `doc_range_bytes`)와 크레이트 내부 헬퍼(`pub(crate)`: `goto_line_offset`, `compact_small`) 제공.
* **통합 상태:** 기존 갭버퍼(`text.rs`), 호환 심(`len`, `is_empty`, `snap_point`, `bytes`, `to_bytes`, `line_start`, `line_end`, `nth_line_start`, `count_lines`, `Editor::delete_range`, `Eol::encode`) 및 `WeaveTree::is_empty` 완전 제거. `Buffer`, `UndoLog`(`Edit::Replace(Replace)` 역패치 CoW 저장), `KillRing`(`Vec<Doc>` + `Doc::slice`), `Editor::apply`, `syntax::highlight_line(&Doc, Range)`(단일 슬라이스 무복사), `render`, `commands`, `search`, `width`, 및 `src/shell/`(`file::save_doc_checked`, `registore::persist_with`)이 모두 네이티브 `weave_tree::WeaveTree` 기반 `Doc`·`Replace` 및 `try_for_each_slice` 스트리밍으로 전환됨(`assert_invariants()`는 핫패스 `O(N)` 방지를 위해 `weave_tree_proptest.rs`에서 명시 호출).
* **구현 상태:** 순수 CoW 기준선 위에 단일 패스 $O(\log P)$ `split_at`, `H1` `Arc<Vec<u8>>` 기반 `Arc::get_mut` 제자리 편집(`<= 1024` B 무이음새 순수 삽입 및 슬라이스 말단·선두 삭제), 스택 기반 이음새 검사가 적용됨(`criterion` 벤치마크 스위트 `crates/weave-tree/benches/weave_tree_bench.rs` 포함). `MAX_SLICE_BYTES = 16 KiB` + SIMD `memchr` 기반 `line_to_offset`/`offset_to_line`은 실측 수십 ns 수준이므로 별도 라인 인덱스 테이블 없이 유지(`H2`).
* **검증:** `#![forbid(unsafe_code)]`, `I-10`·`I-12`·`I-37`(두 크레이트를 검사하는 `crates/neonemacs-core/tests/purity.rs`), `D-01`~`D-05` 단위·`proptest` 스위트(`crates/neonemacs-core/tests/weave_tree_proptest.rs`), 워크스페이스 전체 테스트(`cargo test --workspace`) 및 `cargo clippy --workspace --all-targets -- -D warnings` 통과.
