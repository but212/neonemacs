# Domain Context

> Domain terms, architectural boundaries, design rationale, operational lifecycles, and unified system invariants.

This document establishes the conceptual architecture, domain models, boundary contracts, and design rationale governing `neonemacs`. In case of conflict between prose and invariants, §5 governs.

---

## 1. Architecture Boundaries & Core Identity

`neonemacs` is a lightweight terminal text editor with Emacs key feel, functional purity, zero input latency, exact Unicode/CJK width handling, and single-pass atomic file persistence. Emacs conventions are adopted strictly for key bindings and command names without emulating Elisp, macros, or internal buffer architectures.

### 1.1 Functional Core / Imperative Shell

The system partitions strictly into a pure functional core and an imperative shell communicating via an `Effect`/`Event` contract (I-15).

- **Core (`crates/neonemacs-core`, exposed as `neonemacs::core`)**:
  - `#![no_std]` + `alloc` pure state transition machine: `step(Editor, Event) -> (Editor, Effects)`.
  - Zero `std` / I/O dependencies (I-14): never imports `std`, `mlua`, `crossterm`, `std::fs`, or `std::process`.
  - Public APIs pass state by value (`Editor -> Editor`, `Buffer -> Buffer`, `WindowManager -> WindowManager`). I-18 permits internal helper parameters to borrow local state mutably, without returning or storing mutable references.
  - Built-in command dispatch: `BUILTINS` function-pointer table `fn(Editor) -> (Editor, Option<Effect>)` (I-67).
  - Module privacy: `lib.rs` curates the re-export surface (`effect`, `render`, and `width` are `pub mod`); internal modules (`editor/`, `commands/`, `dispatch.rs`) remain private.
- **Shell (`src/shell`)**:
  - Holds `Editor` in `RefCell<Option<Editor>>` during effect execution and Lua API calls. A transition takes the editor out and puts the returned editor back before running any effects (I-21).
  - Terminal I/O: raw mode, alternate screen buffer, differential ANSI rendering (`session/screen.rs`).
  - Storage I/O: single-pass atomic temp-file saves (`crates/registore`), lexical path resolution, external modification detection (`file.rs`).
  - Process execution: background worker threads for non-blocking shell commands (`src/shell/mod.rs`).
  - Scripting: embedded Lua 5.4 runtime and bundled script evaluation (`lua/`).
  - Startup orchestration: command-line flag parsing and initial editor construction (`startup/`).
- **Effect & Event contracts**:
  - `Effect`: `StatDisk`, `WriteFile`, `ReadFile`, `ProbeRecovery`, `DeleteRecovery`, `RunShell`, `RunLua`, `ReloadInit`, `Suspend`.
  - `Event`: `Key`, `Run`, `Disk`, `Written`, `FileRead`, `RecoveryProbed`, `RecoveryCleanupFailed`, `ShellDone`, `LuaDone`, `InitLoaded`.
- **`Editor` internal state** (`crates/neonemacs-core/src/editor/`, rooted at `mod.rs`; private to `editor`, I-32):
  - Document & interaction fields directly on `Editor`: `BufferPool`, `WindowManager`, `KillRing`, `Mode`, `last`/`prev` `LastCommand`, echo-area message buffer, `quit` flag, `pending_recoveries`.
  - `Settings`: `Config`, `Keymap`, `KeyAliases`, `SyntaxRegistry`, `commands` (`BTreeSet<String>`), `cwd`.

### 1.2 Platform & Runtime Environment

- **Cross-Platform Host Boundary**: Functional core has zero platform dependencies; host syscalls (raw terminal, atomic rename, process spawning across Linux, macOS, Windows) stay in the imperative shell.
- **Terminal Protection Domain (`TerminalGuard`)**: `TerminalGuard` exits raw mode and restores the primary screen buffer on drop or through its panic hook (I-53).
- **Execution Budget & Simplicity**: Targets stripped release binaries under 5MB and instant startup by avoiding async runtimes and external GC outside sandboxed Lua.

---

## 2. Glossary & Domain Models

### 2.1 Buffers, Windows, and Files

- **`Buffer`**: Core text storage and metadata entity:
  - `Doc` (`Weave Tree`): Summarized immutable CoW slice B-Tree (`MAX_FANOUT = 32`, `MIN_FANOUT = 16`, `CHUNK_CAP = 4096`, `MAX_SLICE_BYTES = 16384`) over shared byte slices interpreted as strict RFC 3629 `Unit`s. For $P$ slices, line/offset queries take $O(\log P)$, while edits using one-pass tree splits take $O(\log P)$ worst case (`D-01`..`D-05`).
  - `saved_point`: Per-buffer cursor byte offset.
  - `Mark`: Optional anchor byte offset. Active mark forms the active region; inactive mark is preserved for position swapping (I-47).
  - `Eol`: Buffer line termination convention (`Lf` or `Crlf`).
  - `UndoLog`: Transactional edit history stack bounded by `Config.undo_limit`.
  - `Backing`: Storage binding: `None` (ephemeral), `Scratch` (`*scratch*`, I-42), or `File { path, disk }` (bound to a lexically resolved path key).
  - `modified`: Dirty state tracked by edit and baseline transitions, not by comparing document bytes (I-03).
  - `view_only`: Read-only flag rejecting edits, `toggle-eol`, and `query-replace` (I-06).
  - `epoch`: Generation counter incremented on baseline changes (`record_saved`, `replace_from_disk`, `mark_clean`, `with_text`).
- **Buffer & Window invariants**:
  - `BufferPool` contains >= 1 buffer at all times (I-08).
  - Closing the last buffer spawns an empty `*scratch*` with the configured `default-eol`.
  - Closing any visited buffer retargets viewing windows to a surviving buffer (I-08).
  - Multiple windows can observe the same buffer with independent view cursors (`point`) and scroll tops (`top`).
- **`Unit::Raw`**: Non-UTF-8 (overlong, surrogate, or incomplete) byte preserved byte-exact across open, edit, and save cycles (`D-01`).
- **`DiskCheckpoint`**: File metadata (`mtime: Duration` since the Unix epoch, `size: u64` in bytes) shared by reads, inspections, and successful writes.
- **`DiskState`**: Recorded buffer baseline: `Known(DiskCheckpoint)`, `Missing` (observed absence), or `Unknown` (no reliable baseline). A loaded file can lack a checkpoint but cannot report confirmed absence.
- **`FilePath`**: UTF-8 path key constructed exclusively through `FilePath::resolve(cwd, input)`. Normalizes `/` and `\` separators while preserving drive/UNC prefixes, drops `.`, and folds `..` without consulting the filesystem. The result can remain relative, for example with an unrooted `cwd` or a drive-relative input on a different drive. Non-UTF-8 paths are rejected at the shell boundary. At most one buffer per lexical key; the shell separately checks destination aliases on save (I-37).
- **`StatTarget`**: Purpose of disk inspection: `Save(id)` (conflict check before write) or `SaveAs(id)` (overwrite check on existing target). `StatOutcome` distinguishes `Missing`, `Present(DiskCheckpoint)`, and `Failed`. Unlike the stored `DiskState` checkpoint, a failed inspection cannot be treated as absence.
- **`ReadTarget`**: Purpose of file load: `Open { line, show }` (new buffer creation) or `Revert(id)` (reloading existing buffer).
- **Oversized file rejection**: The shell returns `ReadOutcome::TooLarge` without reading the body when the file exceeds the requested `max-file-size`. The core reports the limit and leaves buffers unchanged (I-04).
- **`Confirm`**: Modal yes/no confirmation prompt: `SaveExternal`, `OverwriteFile`, `QuitUnsaved`, `KillModified`, `RevertModified`, `RecoverFile`.
- **`Eol`**: Line termination convention (`Lf` `\n` or `Crlf` `\r\n`), determined by majority vote upon reading. Normalized in memory to `\n` (isolated `\r` preserved); CRLF restored upon writing. `toggle-eol` records undoable `Edit::SetEol` and marks the buffer modified.

### 2.2 Edit History and Anchors

- **`Edit`**: Primitive buffer mutations: `Replace(Replace { offset, delete_len, insert: Doc })`, `InsertInline { offset, data: InlineBytes }` (stack-allocated `<= 16` B fast path), and `SetEol { from, to }`. Sole mutation path through `Editor::apply(Edit)` (I-31).
- **Anchor snapping**: All cursor movements, mark placements, and edits clamp and snap `point` and `mark` within `0..=total_bytes()` to valid UTF-8 boundaries (`Doc::floor_boundary`, `ceil_boundary`, I-01).
- **`UndoLog` & `Group`**:
  - In-memory Emacs-style undo (`C-/`, `C-_`, `C-x u`) recording inverse edit transactions (`Doc::apply` returns `(next_doc, inverse_replace)` directly with CoW structural sharing), plus `redo` (`C-M-_`, `M-x redo`) stepping forward through an active `LastCommand::Undo`/`Redo` chain; no redo tree.
  - Consecutive `self-insert` insertions amalgamate into a single group up to `amalgamating-undo-limit` (default 20 characters). Non-insert commands immediately seal the group.
  - Clean state restoration (I-41): undo groups opened while clean record save epoch. Undoing the full group restores clean status (`modified = false`) iff epoch matches.
  - Whole-buffer replacements (`Buffer::with_text`: revert, shell output) wipe undo history to prevent stale offset replay (I-34).
  - `Config.undo_limit` governs the undo byte budget (I-35). Undo compacts inverse inserts of at most `CHUNK_CAP` (4 KiB) when they would retain more than `CHUNK_CAP` backing bytes. Each text edit then charges the greater of its logical edit size and the sum of inverse backing buffer lengths (`Vec::len()`) per slice, counting shared buffers more than once and excluding unused capacity. Closed groups exceeding a positive limit are evicted immediately on boundary.
- **`KillRing`**: Ring buffer of CoW `Doc` slices (`Vec<Doc>`) capped at `kill-ring-max` entries (default 120) per `push` (I-26). `kill_range` and `kill_ring_save` extract slices in $O(\log P)$ worst-case time via `Doc::slice`, consecutive kills (`kill-line`, `kill-word`, `C-w`) merge via `Doc::apply` (I-09), and `yank` / `yank-pop` insert `Doc` directly without UTF-8 re-parsing. `yank-pop` cycles entries strictly immediately after `LastCommand::Yank` (I-38). If the yank joined neighboring bytes into a UTF-8 unit, `yank-pop` leaves the text and ring unchanged.

### 2.3 Zero-Overhead Atomic Persistence (Registore)

- **Single-Pass Atomic Rename Swap (`crates/registore`)**: Replaces WAL and recovery replay with `registore::persist_checked`. Writes stream `Doc::try_for_each_slice` directly to a PID- and sequence-isolated sibling `.filename.<pid>_<seq>.tmp` file (`OpenOptions::create_new(true)`) without intermediate heap copies or double-writes (single-pass `1x` write), call `file.sync_data()` (`fdatasync`), atomically replace the target relative to the same open parent directory, and best-effort `sync_all()` the directory. The visited parent is checked before and after the rename; a detected change is reported without marking the buffer clean. On Linux, `open_ambient_dir` opens the parent directory with `O_PATH | O_DIRECTORY | O_CLOEXEC` via `rustix` instead of `cap_std::fs::Dir::open_ambient_dir` so `musl` targets succeed.
- **Explicit Save Only**: Persistence occurs strictly on explicit `Effect::WriteFile` (`C-x C-s`, `write-file`), delegated from `save_requested_doc` -> `file::save_doc_checked` (which validates destination ownership and preserves symlink canonicalization, permissions, and `Eol::Crlf` encoding). `*scratch*` is ephemeral in memory.
- **Zero-Code Recovery**: Reading loads the canonical target file directly. Failures before replacement leave the target untouched; staging cleanup is best-effort and subject to the platform limitation in §3.1.

### 2.4 Keys, Input, and Modal Interaction

- **Two-Tier Input Architecture**: Partitions into an immutable core *Survival Set* (`Keymap::survival()`) for basic editing, navigation, and saves without config, plus an *Extended Dispatch Layer* from bundled and user Lua keymaps.
- **Unified Command Model (I-67)**: A built-in invocation returns the next editor and at most one new effect, without receiving any pending effects. Dispatch appends the new effect, if any, after those already pending. Follow-up prompt keys and host events are separate transitions.
- **Modal State Transitions & Invariant Totality**: Confirmations and argument prompts (disk conflict, overwrite, buffer termination, unsaved exit, query-replace) construct explicit modal objects on `Editor::mode` and enforce total key resolution (I-46): every key either mutates state or explains rejection in the echo area.
- **Internationalized Input Translation (`KeyAliases`, I-48)**: Maps non-Latin layouts (e.g. Korean 2-set) to ASCII exclusively for modal prompt answers and fallback prefix/modifier lookups when exact matching fails, bypassing self-insert, prompt input, and search queries.
- **Prefix Sequence State Machine**: In normal mode, unprefixed `C-x` and `Esc` enter pending prefix mode (I-47); `C-g` cancels before lookup even with a pending prefix (I-53). Binding registration uses the same routing rules and rejects sequences reserved for those actions. `C-x ESC` is still bindable: `Esc` only starts a Meta prefix when there is no pending prefix.

### 2.5 Typography, Display, and Terminal

- **Display Metrics & Width Model**: `Metrics` decouples visual columns from byte/char counts, handling 1-column ASCII, 2-column East Asian Wide/Fullwidth (Hangul, CJK), 0-width combining characters, control representations, and configurable East Asian Ambiguous widths.
- **Decoupled Visual Projection (`render_windows_into` / `render_windows_with_scratch`)**: Viewport scrolling (`scroll_with_areas`) and window-rectangle layout stay in `neonemacs-core::render`, while cell-grid assembly (`src/shell/render/`) writes a flat character grid with semantic style tokens (`TokenKind`) into a reusable double buffer (`ShellSession::curr_cells` / `prev_cells`). ANSI escape generation stays quarantined in `session/screen.rs` (I-22), keeping diffs, column math, and cursor coordinates escape-free.
- **Modeline (Status Horizon)**: Status line between viewport and echo area showing buffer title, modification state (`--` clean, `**` modified), read-only suffix (` (view)`), line-ending (`Lf` vs `Crlf`), cursor coordinates, and scroll percentage.
- **Viewport Clamping**: Scrolling and re-centering clamp scroll tops to valid line starts and buffer boundaries. `Window.height` reports the text rows before the modeline, including zero; scroll adjustment alone uses an effective minimum of one row (I-69).
- **Bounded Syntax Context**: Rendering warms only the complete line states needed to start visible text rows, under one shared work budget across windows. Requests for the same buffer are merged, scanning stops at the last requested state not already cached, and buffers with pending work take turns starting the pass. The charge includes bounded forward newline probes, indexed seeks, and a minimum per line so empty lines also consume budget. A whole-line pass must also fit a conservative charge for delimiter and keyword/type comparisons; otherwise it uses the resumable scanner. Document size alone does not disable syntax. If multi-line context is missing or the visible line preview exceeds its tokenization budget, the renderer still draws the text and cursor without token highlighting. When a line spans multiple passes, later renders resume it without publishing its end state until completion. The renderer retains at most 4,096 prefix states per buffer, the states needed for its last visible viewport ranges, and one scan position. Jumping backward to evicted context may require rescanning; an explicit `Buffer::ensure_syntax_cache` call can still request a larger contiguous prefix (I-51).

### 2.6 Configuration, Lua Runtime, and CLI

- **Closed Configuration Model (`Setting`, I-52)**: Closed `Setting` enum: `Config::get` is total; `Config::set` parses incoming values into typed domain primitives (`Eol`, `Metrics`, bounded numeric ranges) at ingress (I-11), making invalid configurations unrepresentable. `Config` stores `tab-width` and `ambiguous-width` together in `Metrics`; other on/off settings use named boolean fields and typed getters. `tab-width` defaults to 8. On 64-bit targets it uses the full `NonZeroU8` range supported by `Metrics` (1–255 columns). Narrower targets retain the previous cap of 16 because wider tab stops can overflow `usize` display columns on moderately sized lines.
- **Panic Room Safeguards (I-53)**: Permanent safeguards (terminal raw mode restoration, external modification validation, modal confirmations, `C-g`/`Esc` cancellation) that settings, Lua extensions, and key rebinding cannot disable.
- **Lua Extensibility & Sandbox Boundary (I-57)**: Sandboxed Lua 5.4 with `io`, `os`, `package`, and dynamic loading removed; extensions access only safe editor APIs (pure buffer inspection and character-snapped mutation, declarative syntax registration, keybindings, and commands).
- **Transactional Configuration Lifecycle (I-54, I-58)**: Evaluates configuration against an isolated candidate editor; success atomically swaps settings and Lua state while preserving active buffers, windows, and edit histories, while errors discard the candidate and log full diagnostics to `*init-log*`.
- **Deterministic CLI Invocation Model (I-39)**: Single-pass argument classification separates immediate headless queries (version, usage help) from interactive bootstrapping and target file parsing.

---

## 3. Operational Lifecycles

### 3.1 Save & Atomic File Persistence

- **Optimistic Concurrency & Validation**: Core emits `StatDisk` to compare the current destination with the recorded `DiskState`. An own-file save to a missing path skips confirmation only if the recorded baseline is also `Missing`. The shell reports a missing target only when the metadata lookup returns `NotFound`. Other lookup errors and errors reading the modification time produce a failed inspection; the core reports the failure and does not emit a write.
- **Conflict Resolution**: External modification detection routes to modal confirmation (`Confirm::SaveExternal`, I-04), which retains the checked path. An own-file save is canceled if the buffer no longer visits that path when the stat reply or confirmation is handled. Save-as refuses destinations visited by another buffer, checking again after the stat reply and when an overwrite is confirmed (I-37). An existing unvisited destination requires overwrite confirmation (`Confirm::OverwriteFile`).
- **Atomic Staging & Commit**: Only one write per destination path can await its completion reply; another write to that path is refused while it is pending. The shell checks both the requested path and its resolved destination against other buffers' file paths, including symlinks whose final file does not yet exist. `registore::SaveDestination::compare_path` supplies read-only evidence for shell ownership checks. It uses canonical paths and compares resolved parent directory IDs when parent paths differ, so alternate mount paths to the same directory are not treated as distinct. When different names in the same directory both exist, it uses metadata from the open parent: different file IDs prove distinct entries, but a shared ID alone cannot distinguish a filename alias from separate hard links. For missing names it uses conservative filename checks that account for case and normalization. The shell refuses the save if another buffer's path cannot be resolved or if the names might be aliases. Ownership checks never create or delete probe entries. `registore::persist_checked` verifies the resolved destination against the open parent used for atomic rename. Immediately before and after rename it rechecks the requested path and invokes the shell's ownership check. A changed destination or a new ownership conflict is reported as a save error, even if the rename already happened. The `registore` crate creates PID- and sequence-isolated temporary files, buffers writes, and calls `sync_data` before atomic replacement. On Windows, it keeps the staging file open without delete or write sharing, commits it by handle into the open destination directory, and requests deletion by handle on pre-commit failure. For Windows commits, `persist_checked` uses the validated canonical basename for an existing entry and applies ordinary Win32 trailing-dot and trailing-space normalization to missing names, but not to verbatim or device paths. Ownership comparison uses the same resolution, and the originally requested path is still rechecked. Other platforms retain path-based staging. After a successful rename, no backend cleans up the former staging name.
- **Lossless document encoding (I-68)**: A normal file save in LF mode refuses a document containing `\r\n` bytes, because reopening would interpret them as a CRLF terminator and discard the literal `\r`. The check runs across document slices before creating missing parent directories or staging the file. The destination is not replaced on rejection; the error directs the user to exit `view-mode` if read-only, then use `toggle-eol` to save as CRLF. Reads still detect EOL by majority, and recovery snapshots use their own stored EOL metadata.
- **Limitation — non-Windows staging identity**: Atomic replacement applies to the directory entry, not to the identity of the staged file. On non-Windows platforms, commit and pre-commit cleanup act on the staging basename relative to the held parent. If another actor can replace that basename before either operation, commit can publish the replacement and failure cleanup can unlink it. This limitation is accepted to preserve existing save permissions and compatibility. It does not override I-37's destination ownership checks or I-66's recovery directory requirements.
- **Metadata Reconciliation**: A write reply returns the original `WriteRequest`, which carries the source binding and destination. A successful reply also reports filesystem metadata and the revision captured from the written text and EOL (I-05). An accepted reply advances the save epoch and clears `modified` only if the current revision matches. If the source binding changed or another buffer claimed the destination, the write does not rebind or mark the source clean. If replacement completes but fresh metadata is unavailable, the shell reports that the file was written but no checkpoint was obtained. The reply releases the pending write without changing the buffer's binding or clean state. Write failures preserve dirty buffer state. Stat and revert replies for closed buffers are ignored; write replies for closed buffers release the pending write without updating any buffer.

### 3.2 Ingress and Buffer Creation

- **Lexical Ingress**: Input is resolved once (`FilePath::resolve`, I-37). File effects and replies carry that `FilePath` unchanged. Opening a visited path reuses its buffer without reading the file or changing its saved point; interactive `find-file` also selects it.
- **Boundary Validation**: File size boundaries enforce upfront rejection (I-04) when exceeding configured thresholds, preventing partial allocations or truncated writebacks.
- **Buffer Reversion**: `Event::FileRead` with `ReadTarget::Revert(id)` installs the normalized text and detected EOL together, resetting undo history and marking the matching file buffer clean. Hosts with a disk snapshot must use this event rather than returning `Buffer::replace_from_disk` from an editor callback, which cannot set a different EOL (I-31).

### 3.3 Interactive Search & Transactional Replacement

- **Incremental Match Projection**: Incremental search updates match coordinates dynamically and highlights matches on the selected window (I-47).
- **Grouped Replacement**: Query replacement applies each accepted match immediately. Stopping leaves completed replacements in place and closes their single undo group, which can be reverted in one step if retained within the undo budget (I-35). Modality enforces total key resolution (I-46); read-only buffers reject replacement (I-06).

### 3.4 Asynchronous Background Execution

- **Worker Thread Isolation**: Background shell commands run on isolated OS worker threads without blocking the UI (I-24).
- **Non-Blocking Feedback**: Event loop polls completion channels every 50ms with an echo-area spinner, suppressing animation updates during modal prompts.
- **Resource Caps**: Concurrent background executions are refused. Stream outputs are capped at 4 MiB per stream and routed to dedicated unbacked output buffers.

### 3.5 Configuration Lifecycle & Atomic Hot-Reload

- **Bundled Bootstrap**: Initialization runs bundled declarative syntax and keymap definitions in fixed order before user configuration.
- **Transactional Sandboxing (I-54)**: `init.lua` runs in an isolated candidate sandbox. Full success commits; syntax or runtime errors discard candidate changes, log full diagnostics to `*init-log*`, and show error summaries without partial state corruption (I-55).
- **Runtime Hot-Reload (I-58)**: Re-evaluates configuration against a candidate state, atomically swapping settings and Lua state on success while preserving active buffers, windows, kill ring, and undo history. Failures keep existing settings and Lua runtime without rebuilding a fallback; only startup builds bundled state after a rejection. `InitLoaded` reports that outcome to the core for messages and logging; it does not adopt settings itself. Lua config evaluation uses the same recovery policy as file opening.

---

## 4. Design Rationale

### 4.1 Core, Shell, and Output

- **Pure state machine with value semantics**: Core transitions move ownership via `step(Editor, Event) -> (Editor, Effects)`; internal helpers may borrow local state mutably without exposing or storing mutable references (I-18). When a shell callback needs to run a transition, it takes `Editor` from the optional slot and restores it without holding the slot borrow across `step` (I-21). Eliminates mutable borrow conflicts across Lua re-entrancy and workers; enables 100% in-memory deterministic testing of file saves and conflicts. *Rejected*: In-place interior mutability; persistent undo files (`.<name>.undo`).
- **Crate isolation**: Core is isolated in `crates/neonemacs-core`. Purity test (`tests/purity.rs`) forbids dependencies on I/O crates (`crossterm`, `mlua`) and std I/O (`std::fs`, `std::process`) (I-14). Prevents side-effect leakage into domain logic at compile time.
- **Terminal escape isolation**: `Cell` values store pure characters and stylistic token tags. ANSI escape generation is deferred entirely to terminal rendering (`session/screen.rs`) (I-22), preventing escapes from corrupting width calculations, cursor placement, and differential diffs.
- **Synchronous background threads over async runtimes**: Background tasks use dedicated OS threads with standard channels (`mpsc`) polled at 50ms (I-24). Avoids async runtime bloat (Tokio/async-std) to meet the <= 5MB binary budget while keeping zero-latency UI.

### 4.2 Files and Persistence

- **Oversized file rejection upfront**: Files exceeding `max-file-size` (default 512 MiB) are rejected during read targets without loading partial bytes (I-04). Avoids opening truncated prefixes that risk destroying unread data on save. For accepted files, streaming document allocation failures return an I/O error without publishing a partial buffer.
- **Lexical path canonicalization**: Paths normalize strictly via lexical folding (`.` dropped, `..` folded) against working directory without resolving symlinks (I-37), ensuring deterministic buffer mapping without symlink loops or blocking.

### 4.3 Editing and Text Model

- **Immutable CoW slice B-Tree (`Weave Tree`)**: `Doc` (`weave_tree::WeaveTree` in `crates/weave-tree/`, with line/offset and compaction helpers in `crates/neonemacs-core/src/lib.rs`) replaces the gap buffer (`text.rs`). Keeps strict RFC 3629 `Unit` boundaries (`D-01`), one-pass O(log P) split-based edits and O(log P) line-index queries (`D-02`, `D-03`), CoW sharing for `UndoLog` inverse `Replace` patches (`D-04`), and a value-passing public API (`D-05`, I-18); `H1` (`Arc<Vec<u8>>` + `Arc::get_mut` in-place append) and the `H2` tree constants were validated by benchmarks. The current Criterion target (`crates/weave-tree/benches/weave_tree_bench.rs`) measures fixed workloads, not the historical `H2` parameter sweeps.
- **Safe edit pipeline**: Live edits, including EOL conversions, pass through `Editor::apply(Edit)` (I-31). File load, revert, and recovery set the encoding of a starting or replacement state rather than recording an edit. Startup configuration can also set the encoding of the fresh candidate's clean scratch, even if configuration made it view-only or undid text edits. Retained EOL undo entries keep their encoding baseline.
- **Save epoch clean tracking**: Undo groups record save epoch if opened while clean. Undoing such a group restores clean status iff the epoch matches (I-03, I-41). Ordinary edits that happen to recreate the baseline leave the buffer dirty.
- **Whole-buffer replacement**: `Buffer::with_text` wipes the undo log and snaps buffer-owned anchors (I-34). Hosts can use `Editor::replace_buffer_snapshot` to install text and EOL together, even in read-only buffers, without changing the backing. A changed document root or EOL marks a file-backed buffer dirty; other snapshots preserve the modified flag. `Editor` reconciles anchors for every window visiting the updated buffer in the same transition (I-01). Installing a different document revision in the selected buffer clears its command chain so that undo starts from the installed history, and cancels incremental search or query replacement against the old revision. Reverts, crash restores, and shell output also reset vertical scroll in affected windows without resetting their horizontal offsets.
- **Editing commands via Lua & core text transforms**: Bundled `text.lua` registers word, buffer-motion, kill, and mark commands over character-snapped buffer APIs. `fill-paragraph` and `comment-dwim` run directly in `neonemacs-core` (`commands/text.rs`) without copying document text into the Lua heap; a comment operation publishes its edits together as one undo group, and both commands reject more than 16 MiB of output growth without publishing edits.

### 4.4 Lua Runtime and Configuration

- **Restricted sandbox**: Sandbox provides base utilities, `string`, `table`, `math`, `utf8`, exposing only safe editor APIs (`buffer.*`, `syntax.*`, `bind`, `command`, `set`) (I-57). Restricts scripts to editor configuration without arbitrary OS or network access.
- **Closed configuration schema**: Configuration levers are strictly defined by closed `Setting` enum (I-52). `Config::get` is total; `Config::set` parses strings into strongly-typed domain primitives (`Eol`, `Metrics`, `usize`), eliminating invalid runtime states.
- **Atomic configuration reload**: `reload-init` evaluates scripts in an isolated candidate runtime; state commits only upon 100% successful execution (I-54, I-58), preventing partial or broken configuration states.

### 4.5 Keys and Input Mapping

- **Survival keys + M-x design**: Default bindings provide only essential survival keys; all other operations use `M-x` or Lua bindings. Minimizes cognitive load, eliminates terminal keycode collisions, and guarantees cross-platform consistency.
- **Modal and prefix alias fallback**: Key aliases translate single non-ASCII characters to ASCII graphics characters exclusively for modal confirmations (`Confirm`, `query-replace`) and fallback prefix lookups (I-48). Enables non-Latin keyboard layouts (e.g. Korean 2-set) to execute commands and confirm prompts without intercepting document text.

---

## 5. Unified System Invariants

This table consolidates all operational and structural invariants governing `neonemacs`. Invariant IDs are permanent and never recycled.

| ID | Invariant Definition | Enforcement Mechanism |
| :--- | :--- | :--- |
| **I-01** | Cursor (`point`), saved cursor (`saved_point`), and `mark` are strictly clamped within `0..=len` and snapped to valid UTF-8 character boundaries. | Runtime (`Buffer` encapsulation, `Editor::apply`, `Editor::with_buffer`, `Editor::replace_buffer_text`) |
| **I-02** | Document byte and `Unit` boundaries are strictly local, continuous, and never split across `ByteSlice` leaves (`D-01`). | Data structure (`crates/weave-tree/`) |
| **I-03** | Clean (`modified = false`) tracks edit history, not byte equality with disk. Edits mark the buffer modified even when they recreate the baseline. Replacing a file-backed snapshot with a different document root or EOL also marks it modified. Saving the current revision, reverting, explicitly marking a state clean, and undoing an epoch-matched clean group (I-41) clear it. | Runtime (`Editor::apply`, `Editor::undo_command`, `Editor::record_written`, `Editor::replace_buffer_snapshot`, `replace_from_disk`, `mark_clean`) |
| **I-04** | Saving checks for external disk modification (including files created externally after open). An own-file save to a missing target requires confirmation unless absence was previously recorded. `write-file` confirms existing target overwrite. A failed destination inspection never authorizes a write. Files exceeding `max-file-size` are rejected upfront without partial buffer creation. `WriteFile` is emitted only for the validated or confirmed path. For an own-file save, that path must still be the buffer's file. | Type (`StatOutcome`, `ReadOutcome`, `Confirm::SaveExternal`) + Runtime (`inspect_disk`, `disk_inspected`, `confirmed`, `read_raw`, `file_read`) |
| **I-05** | At most one write per destination path awaits a terminal reply. A successful write reply requires a `DiskCheckpoint { mtime, size }` and the written revision. Missing metadata after replacement is reported and cannot update the buffer's binding or clean state. The buffer records the metadata when the reply is accepted for its file binding (I-36, I-37); a different written revision leaves the current revision dirty. | Type (`Event::Written`, `DiskCheckpoint`, `BufferRevision`, `Buffer::record_saved`) + Runtime (`Editor::begin_write`, `Editor::finish_write`, `shell::file::save_doc_checked`) |
| **I-06** | A view-only buffer (`view_only = true`) strictly rejects text modifications, `toggle-eol`, and query-replace operations. | Runtime (`Editor::apply`, `start_query_replace`) |
| **I-07** | *Retired*: Merged into I-04 and I-06. | - |
| **I-08** | At least one buffer exists at all times. Closing the final buffer spawns an empty `*scratch*`. Closing a visited buffer safely retargets viewing windows to a surviving buffer. | Runtime (`BufferPool`) |
| **I-09** | Consecutive kill commands append removed text segments to the same kill ring entry. | Runtime (`KillRing::append_last`) |
| **I-10** | *Retired*: Removed along with persistent undo (`.<name>.undo`). | - |
| **I-11** | Configuration settings validate value ranges and types at ingress. String values parse into domain types (`Eol`, `Metrics`). `tab-width` accepts integers from 1 to 255 inclusive on 64-bit targets, and from 1 to 16 on narrower targets. Invalid `set` calls make no state modifications. | Runtime boundary (`Config::set`) + regression tests (`tab_width_respects_the_target_column_range`, `expand_tabs_inserts_spaces_to_next_stop_as_one_undo_step`) |
| **I-12** | Key bindings are single keys or `C-x` two-key sequences. The sequences `C-g`, `C-x`, `ESC`, and `C-x C-g` can be parsed but cannot be registered as bindings. A Lua `bind` of a reserved sequence returns an error, subject to I-54 when it propagates from `init.lua`. | Type (`KeySeq`, `BindableKeySeq`) + Parser boundary (`parse_key_seq`) + shared routing (`Prefix::lookup_key`) |
| **I-13** | *Retired*: Merged into I-04 and I-06. | - |
| **I-14** | `neonemacs-core` never imports I/O crates (`crossterm`, `mlua`); usage of `std::fs` and `std::process` is strictly forbidden. | Crate graph (`Cargo.toml`) + text scan (`tests/purity.rs`) |
| **I-15** | Every `Effect` is answered by at most one `Event`. Each issued `WriteFile` requires a `Written` reply, even when the host skips or cancels the write. Interactive `RunShell`, `ReloadInit`, and `Suspend` are handed to `ShellSession`; concurrent `RunShell` rejection yields no event. | Type (`shell::perform`) + Runtime (`handle_interactive`, `Editor::finish_write`) |
| **I-16** | *Retired*: Removed along with persistent undo. | - |
| **I-17** | *Retired*: Renumbered as I-21. | - |
| **I-18** | In `neonemacs-core` and `weave-tree`, internal function and inherent method parameters may use `&mut` for local work. Unrestricted `pub` signatures, trait declarations and implementations, return types, type aliases, and fields must not expose `&mut`. | Syntax-based purity scan (`crates/neonemacs-core/tests/purity.rs`) |
| **I-19** | Selected window index is strictly bounded: `selected < layout.leaf_count()`. | Runtime (`WindowManager`) |
| **I-20** | Any buffer ID passed to `with_buffer` exists within the buffer pool. | Runtime (`BufferPool::with_buffer`) |
| **I-21** | Effect execution only holds a short immutable borrow scoped strictly to slice reads during `WriteFile`, and no borrow is held across Lua invocations. | Runtime (`shell::perform`, Lua `run`) |
| **I-22** | Terminal ANSI escape sequences do not affect character display widths, coordinate mapping, or differential screen updates. | Type + Output render queue (`session/screen.rs`) |
| **I-23** | *Retired*: WAL persistence replaced by Registore single-pass atomic rename swap (`crates/registore`). | - |
| **I-24** | Background shell execution is non-blocking with spinner animation; concurrent execution requests are rejected with busy notices. | Runtime + Worker thread channel (`mpsc`) |
| **I-25** | *Retired*: Replaced by Registore pre-commit isolation and atomic rename swap. | - |
| **I-26** | `KillRing` is encapsulated, maintaining at most `kill-ring-max` entries per `push`. | Data structure (`KillRing`) |
| **I-27** | Syntax highlighting definitions are purely declarative in `SyntaxRegistry`. | Data structure (`SyntaxRegistry`) |
| **I-28..30** | *Retired*: Pruned with low-frequency text commands migrated to Lua. | - |
| **I-31** | Text and EOL edits go through `Editor::apply(Edit)` (updating undo and `modified`). Whole-document replacements reset undo (I-34) and can install a replacement EOL. File load and fresh startup scratch initialization can also set the initial EOL. General live buffer callbacks cannot change EOL. | Runtime (`Editor::apply`, `Editor::with_buffer`, `Editor::replace_buffer_snapshot`, `Buffer::with_text`, `Editor::configure_startup`, load/revert/recovery) |
| **I-32** | `Editor` internal state (`Settings` and private `Editor` fields) is private to `editor`; cross-cutting transitions compose exclusively in `Editor` methods. | Module privacy (`crates/neonemacs-core/src/editor/`) |
| **I-33** | *Retired*: Renumbered as I-31. | - |
| **I-34** | Whole-buffer text replacements (`Buffer::with_text`) wipe undo history to prevent replaying stale offsets against replaced content. | Runtime (`Buffer::with_text`) |
| **I-35** | The undo byte budget, including inverse backing buffer lengths (`Vec::len()` per slice, excluding unused capacity), is governed strictly by `Config.undo_limit`; `UndoLog` maintains no internal limit state, and `close_with_limit` evicts oversized closed groups when `limit > 0`. When the oldest groups are evicted without replacing the document, active undo/redo indices are rebased to the remaining history. | Type (`UndoLog::record(self, edit, limit, clean_epoch)`, `UndoLog::close_with_limit(self, limit)`) + Runtime (`Editor::with_buffer`, `Editor::rebase_undo_chain`) |
| **I-36** | The `write-file` command rebinds the buffer only when handling a successful `Written` reply. The buffer must still exist and its current file path must match the source path in the original write request; no other buffer may visit the destination (I-37). | Type (`Effect::WriteFile`, `Event::Written`, `WriteRequest`) + Runtime (`Editor::record_written`) |
| **I-37** | `FilePath` is constructed exclusively through `FilePath::resolve` (lexical folding of `.` and `..`); at most one buffer visits a given path. Adding a visited path returns its current owner without replacing it. Save-as must not emit or perform a write to a path another buffer visits, or rebind to a path claimed while the write was pending. The shell also refuses a write when a different visited path resolves to the same destination or read-only comparison cannot rule out that conflict. | Type (`FilePath`) + Runtime (`BufferPool::add`, `BufferPool::try_replace`, `disk_inspected`, `confirmed`, `shell::save_requested_doc`, `Editor::record_written`) |
| **I-38** | `LastCommand::Yank` remains valid strictly until the immediately following command or edit. Installing a different document revision in the selected buffer clears its command chain, even when the incoming snapshot shares the old root. A save-baseline update alone does not change the revision. | Runtime (`Editor::apply`, `Buffer` revision identity, `Editor::with_buffer`, `Editor::snap_windows_for_buffer`) |
| **I-39** | Command-line parsing is deterministic via single-pass `parse_args`. `-v` and `-h` exit 0 without initializing subsystems. `--` treats remaining flags as files. Unknown flags exit 2. | Type (`Invocation`) + Boundary (`parse_args`) |
| **I-40** | *Retired*: Renumbered as I-39. | - |
| **I-41** | An undo group opened on clean text records the save epoch. Undoing the entire group clears `modified` iff the epoch matches. | Runtime (`Editor::undo_command`) |
| **I-42** | `Backing::Scratch { .. }` is reserved for the unique scratch slot named `*scratch*`. Outside the core crate the variant cannot be constructed directly; the pool also rejects copied scratch backing in other slots. | Type (`Backing`) + Runtime (`BufferPool`, `switch-to-buffer`) |
| **I-43..45** | *Retired*: Scratch WAL slot, stale WAL quarantine, and WAL probe removed in favor of Registore. | - |
| **I-46** | Modal confirmations (`Confirm`, `query-replace`) handle ASCII case folding (`y`/`n`/`q`), Korean aliases (I-48), and `Esc`/`C-g` cancellations. Unrecognized keys reprompt without state mutation. | Runtime (`answer`, `query_key`) |
| **I-47** | Active mark forms the active region; selected window inverts active region and current search/replace match. Replacing the selected document ends incremental search and query replacement before their old match ranges can be used. Pending prefix keys echo `C-x-` or `ESC-`. `Editor::with_prompt` installs a prompt and assigns it the echo area unless a notice is supplied; `set_message` displays a notice without granting ownership. For compatibility, the next `set_mode` grants ownership when it installs a different prompt whose echo matches that message. Reapplying the same prompt preserves existing ownership; discarded prompt text and explicit `with_prompt` notices cannot grant ownership. The prompt cursor is shown only when the prompt owns the echo area; notices do not erase prompt input. | Type (`Mark`, `Echo`) + Runtime (`Editor::selected_document_replaced`, `Editor::with_prompt`, `Editor::echoed_prompt`, `shell::render::render_windows_into`) |
| **I-48** | Key aliases map a single character to an ASCII graphic character. Applied strictly to modal confirmation prompts and fallback prefix/modifier lookups; never to regular text insertion, prompts, or search queries. | Type (`AliasTarget`) + Runtime (`answer_char`, `handle_normal_key`) |
| **I-49** | `SyntaxDef` requires at least one extension or filename. Filename exact match takes precedence over extension. `heading` prefix colors entire line as keyword without further tokenization. | Runtime (`SyntaxDef::new`, `highlight_line`) |
| **I-50** | `SyntaxDef` maintains keyword and type token lists sorted and deduplicated for binary search lookup. | Runtime (`SyntaxDef::new`) |
| **I-51** | Line lexer is a pure state-transition function (`LexState -> (Vec<TokenKind>, LexState)`) operating one line at a time. Cached line-end states are usable only with the syntax definition that produced them; a definition change cannot reuse its predecessor's states. The cache shares immutable definition data with the registry. Rendering shares one per-pass cache budget across windows, coalesces requests per buffer, stops at the last requested cache miss, and rotates which pending buffer starts. Automatic warming retains at most 4,096 contiguous prefix states, the end states needed by that buffer's most recently requested visible ranges, and one scan position per buffer; it does not build a dense offscreen cache. An explicit `Buffer::ensure_syntax_cache` call may request a larger contiguous prefix. Unfinished lines can resume in later passes; their state is private until completion and is discarded on text replacement, a change to the syntax definition, or an edit on or before the unfinished line. Offscreen text after the last visible line does not affect highlighting through a document-size threshold. Cache warming locates nearby newlines from its current byte offset and charges both forward probes and indexed seeks to the shared budget. Whole-line cache warming and visible-line tokenization account for input bytes and configured delimiter and keyword/type comparisons. Cache warming uses the resumable scanner when that work does not fit. It borrows the current storage slice for byte probes and charges a separate tree-descent cost on each slice lookup. Preview lookahead stops at the scan limit and uses the longest keyword/type byte length computed when the syntax definition is created, without walking the dictionaries. Visible text is drawn without syntax tokens when the preview exceeds its budget or needs an unavailable preceding state. | Runtime (`LineLexer`, `Buffer::prepare_syntax_viewport`, `Buffer::extend_syntax_viewport`, `Buffer::syntax_start_state`, `render::scroll_with_areas`, `shell::render::window_cells_into`) |
| **I-52** | Configuration settings are members of the closed `Setting` enum. `get` is total, `set` is exhaustive, and `set(s, get(s))` preserves state equality. | Type (`Setting`) + Runtime round-trip tests |
| **I-53** | Panic room invariants (terminal restoration, save conflict checks, confirmations, `C-g`/`Esc` cancel) cannot be disabled by configuration, Lua code, or key unbinding. | Type (`Setting` closed set) + Runtime (`C-g` priority) |
| **I-54** | Starting configuration and Lua state is either bundled scripts plus entire `init.lua`, or bundled scripts alone. `reload-init` results in either entire new state or existing state. Partial execution is never observed. | Runtime (`configure`, `ShellSession::reload_init`) |
| **I-55** | An unapplied `init.lua` is never silent: rejection logs full error/traceback text to `*init-log*` and its first line to the echo area. | Type (`InitSource`, `InitLoad`) + Boundary (`init_source`, `read_init_path`) |
| **I-56** | Startup notices never overwrite earlier notices: init error and file notices are concatenated with `; `. | Runtime (`Editor::append_message`) |
| **I-57** | Lua runtime accesses host filesystem and processes strictly via exposed editor APIs; sandbox restricts access to base, `string`, `table`, `math`, and `utf8` without `dofile`, `loadfile`, `load`, `print`, or `warn`. Lua GC finalizers (`__gc`) are not allowed because Lua runs them without instruction hooks. | Boundary (`lua::new_state`) |
| **I-58** | Successful `reload-init` swaps configuration and Lua runtime while preserving buffers, windows, and kill ring. Rejected or Lua-invoked reloads preserve existing state. | Type (`Editor::adopt_settings`) + Runtime (`reload_init`) |
| **I-59** | Explicit `crate::` references between top-level modules in `neonemacs-core` and `weave-tree` are acyclic, except the `commands` ↔ `dispatch` cycle. The scan is syntactic; it does not resolve relative paths, re-exports, or macros. | Purity scan (`crates/neonemacs-core/tests/purity.rs`) |
| **I-60** | `render_windows_into` and `render_windows_with_scratch` maintain a flat row-major grid where `grid.len() == cols * rows`. | Runtime (`shell::render::{render_windows_into, render_windows_with_scratch}`) |
| **I-61** | Recovery file I/O, `.rec` serialization, worker queue, and idle timer state never leak into `neonemacs-core` (which models only pure `Effect`/`Event`/`Confirm` recovery contracts). The core returns an opaque `RecoveryCleanup` token unchanged. It stores only byte frames with a type tag, so dropping it cannot run host destructors. Only the issuing shell interprets the path and file identity data. `crates/neonemacs-core/tests/purity.rs` passes. | Type (`RecoveryCleanup`, `CleanupFrames`) + Boundary (shell-private `CleanupPlan::from_token`) + Purity scan |
| **I-62** | Idle backups never write to `Backing::File` original paths; they target `$XDG_STATE_HOME/neonemacs/recovery/` only. | Boundary (`recovery_dir`, `write_recovery_file`) |
| **I-63** | *Retired*: Unix-only `SIGHUP`/`SIGTERM` signal-triggered `emergency_dump` and `signal-hook` removed in favor of unified cross-platform idle auto-backup (`I-64`) and clean/exit cleanup (`I-65`). | - |
| **I-64** | Idle backup triggers only clone `Doc` ($O(1)$ CoW) and enqueue into a coalescing queue without blocking the main loop on disk I/O. A failed write of the still-current snapshot is retried while idle, no sooner than the configured idle delay (minimum one second); repeated failures of the same snapshot do not repeat the notice. | Runtime (`ShellSession`, `RecoveryWorker`) |
| **I-65** | Clean buffers (`!modified`) and killed buffers (`kill-buffer`) have their `.rec` artifacts removed; normal exit cleans all `.rec` files for the current `pid`. | Runtime (`ShellSession::sync_clean_and_killed_buffers`, `drain_and_stop`) |
| **I-66** | Every `.rec` file is written atomically (`tmp` + `sync_data` + `rename`). Recovery reads and writes share a 1 GiB encoded-body limit, independent of `max-file-size`. Backup workers and restore probes reject symlinked recovery directories, require a private, user-owned directory on Unix, and perform I/O relative to the opened directory handle. Workers check that the configured path still names the held directory before and after writing. Probes only accept regular, non-symlink snapshots. Cleanup after confirmation checks the directory and snapshot identities recorded by the probe, then moves each candidate into a private staging directory and verifies it again before unlinking. A mismatched staged entry is preserved and its location is reported. Backup write failures, unreadable bodies in the newest matching snapshot, and cleanup failures are reported. | Boundary (`src/shell/recovery.rs`, `registore::persist`) |
| **I-67** | A built-in handler receives only the editor and returns the editor and at most one new effect. Dispatch appends that effect without changing pending effects or their order. | Type (`commands::BuiltinFn`) + Runtime (`dispatch::run_named`) + dispatch order test |
| **I-68** | Normal file saves in LF mode refuse a document containing a literal CR immediately before LF, without creating or replacing the destination. Explicitly switching to CRLF permits lossless document encoding. Recovery snapshot encoding is unaffected. | Boundary (`shell::file::save_doc_checked`) + regression tests within and across document slices |
| **I-69** | After layout, `Window.height` records the area's text-row count excluding the modeline, saturating to `u32::MAX`. An area without text rows records zero even though scroll adjustment uses an effective minimum of one row. | Runtime (`render::Rect::text_height`, `render::scroll_window`, `shell::render::window_cells_into`) + zero- and one-row regression test |

### 5.1 Weave Tree Data Structure Invariants (`D-01`..`D-05`)

| ID | Invariant Definition | Enforcement Mechanism |
| :--- | :--- | :--- |
| **D-01** | **Unit Boundary & Strict UTF-8 Integrity**: Every `ByteSlice` endpoint, split point, edit endpoint, and boundary-checked query endpoint lies on a valid `Unit` boundary. Edits, slice streams, and `offset_to_line` return `DocError::InvalidBoundary` for offsets inside a unit; raw byte reads (`byte_at`, `byte_slice_at`) may address offsets inside a unit. Only RFC 3629 UTF-8 sequences decode as `Unit::Char`; all other bytes remain `Unit::Raw(u8)`. Adjacent `Unit::Raw` bytes (up to 3B) across edit seams are re-merged into `Unit::Char` (`k_left`/`k_right` 3-way and 2-way seam merge) without splitting any `Unit` across slice boundaries. | Boundary validation + `compute_seam_merge` (crate-internal `crates/weave-tree/src/utf8.rs`, `proptest`) |
| **D-02** | **Tree Balance, Fanout & Chunk Bounds**: All leaves share equal depth; non-root nodes hold `[MIN_FANOUT, MAX_FANOUT]` children (`16..=32`), root `Leaf` holds `1..=MAX_FANOUT`, root `Internal` holds `2..=MAX_FANOUT`, empty `Doc` has `root == None`. Every `ByteSlice` satisfies `1 <= range.len() <= MAX_SLICE_BYTES` (`16384`). | Encapsulated B-Tree storage `try_from_slices`, `split_at`, `join` (`crates/weave-tree/src/tree.rs`, `assert_invariants`) |
| **D-03** | **Summary Metadata Consistency**: `ByteSlice.line_breaks` equals `count_line_breaks(&buf[range])`; `ChildEntry.summary.(bytes, line_breaks)` equals the sum of its subtree. `Doc::total_bytes()` and `Doc::total_lines()` equal `(bytes, 1 + line_breaks)` of `root` (`(0, 1)` when empty). | `SliceNode::summary`, `ChildEntry::try_new` (`crates/weave-tree/src/tree.rs`, `check_entry`) |
| **D-04** | **Operation Reversibility & Position Independence**: Every successful `apply`/`replace` returns an inverse `Replace` such that `next_doc.apply(inv)` succeeds and restores `doc' == doc`. `Replace` stores only logical offsets and an immutable `Doc`, eliminating dangling references across tree rebalancing. | `Doc::apply` + `weave_tree_proptest` |
| **D-05** | **Observational Purity & Core Isolation**: `Doc` isolates I/O and preserves value-passing public APIs (`I-18`). Internal helpers may borrow local state mutably. `Doc` exposes bidirectional zero-copy streaming via `ControlFlow<B>` closures (`try_for_each_slice`, `try_for_each_slice_rev`, `try_for_each_unit`, `try_for_each_unit_rev`). | `tests/purity.rs` (`I-14`, `I-18`) |

---

## 6. Recording Design Choices & Evolving Context

- **Embedded Contextual Rationale**: Avoid disconnected ADR files; place design choices, constraints, and trade-offs directly in §2, §3, or §4 alongside the concepts they govern.
- **Living Context & Living Updates**: Rewrite context and rationale in place when requirements or assumptions shift so the document reflects the current baseline; git preserves historical deltas.
- **Invariant Synchronization**: Any change to behavioral or structural contracts must immediately update §5 with verifiable enforcement mechanics and an immutable invariant ID.
