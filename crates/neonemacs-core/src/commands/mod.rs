//! Built-in commands by name (§4). Lua commands join this table through `lua.rs`.
//! Each handler returns the next editor and at most one new effect.

pub mod basic;
pub mod file;
pub mod load;
pub mod prompt;
pub mod search;
pub mod shell_output;
pub mod text;

pub use basic::switch_to;
pub use file::{confirmed, declined};
pub use load::{file_read, recovery_probed, request_open};
pub use prompt::prompt_key;
pub use search::{isearch_key, query_key};
pub use shell_output::{init_loaded, lua_done, record_init_error, shell_done};
pub use text::word_range;

use crate::editor::{Direction, Editor, MatchKind, Purpose};
use crate::effect::Effect;
use crate::window::Dir;
use basic::{
    backward_char, delete_backward_char, delete_char, delete_other_windows, forward_char,
    kill_region, kill_ring_save, move_beginning_of_line, move_end_of_line, next_line, other_window,
    previous_line, recenter, set_mark_command, split, view_mode, yank, yank_pop,
};
use file::{save_buffer, save_buffers_kill_emacs, toggle_eol};
use load::revert_buffer;
use prompt::prompt;
use search::start_isearch;
use text::{capitalize_word, comment_dwim_cmd, downcase_word, fill_paragraph_cmd, upcase_word};

/// Function signature of a built-in command.
pub type BuiltinFn = fn(Editor) -> (Editor, Option<Effect>);

macro_rules! state_only {
    ($transition:expr) => {
        |ed| (($transition)(ed), None)
    };
}

/// Every built-in command, by name in alphabetical order (§4).
/// Kept sorted so lookup is O(log N) via binary search.
pub const BUILTINS: &[(&str, BuiltinFn)] = &[
    ("backward-char", state_only!(backward_char)),
    ("capitalize-word", state_only!(capitalize_word)),
    ("comment-dwim", state_only!(comment_dwim_cmd)),
    ("delete-backward-char", state_only!(delete_backward_char)),
    ("delete-char", state_only!(delete_char)),
    ("delete-other-windows", state_only!(delete_other_windows)),
    ("downcase-word", state_only!(downcase_word)),
    (
        "execute-extended-command",
        state_only!(|ed| prompt(ed, "M-x ", Purpose::ExecuteCommand)),
    ),
    ("fill-paragraph", state_only!(fill_paragraph_cmd)),
    (
        "find-file",
        state_only!(|ed| prompt(ed, "Find file: ", Purpose::FindFile)),
    ),
    ("forward-char", state_only!(forward_char)),
    (
        "goto-line",
        state_only!(|ed| prompt(ed, "Goto line: ", Purpose::GotoLine)),
    ),
    (
        "isearch-backward",
        state_only!(|ed| start_isearch(ed, Direction::Backward, MatchKind::Literal)),
    ),
    (
        "isearch-backward-regexp",
        state_only!(|ed| start_isearch(ed, Direction::Backward, MatchKind::Regex)),
    ),
    (
        "isearch-forward",
        state_only!(|ed| start_isearch(ed, Direction::Forward, MatchKind::Literal)),
    ),
    (
        "isearch-forward-regexp",
        state_only!(|ed| start_isearch(ed, Direction::Forward, MatchKind::Regex)),
    ),
    (
        "kill-buffer",
        state_only!(|ed| prompt(ed, "Kill buffer: ", Purpose::KillBuffer)),
    ),
    ("kill-region", state_only!(kill_region)),
    ("kill-ring-save", state_only!(kill_ring_save)),
    (
        "move-beginning-of-line",
        state_only!(move_beginning_of_line),
    ),
    ("move-end-of-line", state_only!(move_end_of_line)),
    ("next-line", state_only!(next_line)),
    ("other-window", state_only!(other_window)),
    ("previous-line", state_only!(previous_line)),
    (
        "query-replace",
        state_only!(|ed| prompt(
            ed,
            "Query replace: ",
            Purpose::QueryFrom {
                kind: MatchKind::Literal,
            },
        )),
    ),
    (
        "query-replace-regexp",
        state_only!(|ed| prompt(
            ed,
            "Query replace regexp: ",
            Purpose::QueryFrom {
                kind: MatchKind::Regex,
            },
        )),
    ),
    ("recenter", state_only!(recenter)),
    ("redo", state_only!(Editor::redo_command)),
    ("reload-init", |ed| (ed, Some(Effect::ReloadInit))),
    ("revert-buffer", revert_buffer),
    ("save-buffer", save_buffer),
    (
        "save-buffers-kill-emacs",
        state_only!(save_buffers_kill_emacs),
    ),
    ("set-mark-command", state_only!(set_mark_command)),
    (
        "shell-command",
        state_only!(|ed| prompt(ed, "Shell command: ", Purpose::ShellCommand)),
    ),
    (
        "split-window-below",
        state_only!(|ed| split(ed, Dir::Below)),
    ),
    (
        "split-window-right",
        state_only!(|ed| split(ed, Dir::Right)),
    ),
    (
        "switch-to-buffer",
        state_only!(|ed| prompt(ed, "Switch to buffer: ", Purpose::SwitchBuffer)),
    ),
    ("toggle-eol", state_only!(toggle_eol)),
    ("undo", state_only!(Editor::undo_command)),
    ("upcase-word", state_only!(upcase_word)),
    ("view-mode", state_only!(view_mode)),
    (
        "write-file",
        state_only!(|ed| prompt(ed, "Write file: ", Purpose::WriteFile)),
    ),
    ("yank", state_only!(yank)),
    ("yank-pop", state_only!(yank_pop)),
];

/// Looks up a built-in command by its exact name via binary search.
pub fn find(name: &str) -> Option<BuiltinFn> {
    BUILTINS
        .binary_search_by_key(&name, |(n, _)| *n)
        .ok()
        .map(|idx| BUILTINS[idx].1)
}

/// Whether `name` is a built-in command.
#[must_use]
pub fn is_builtin(name: &str) -> bool {
    find(name).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn basic_command_preserves_pending_effects() {
        use crate::dispatch::run_named;
        use crate::test_support::editor_with;
        use alloc::vec;

        let pending = vec![
            Effect::RunLua {
                name: "pending".into(),
            },
            Effect::ReloadInit,
        ];
        let (ed, fx) = run_named(editor_with("가"), "forward-char", pending.clone());
        assert_eq!(ed.window().point, "가".len());
        assert_eq!(fx, pending);
    }

    #[test]
    fn builtin_returns_only_its_own_effect() {
        let (_, effect) = find("reload-init").unwrap()(Editor::default());
        assert_eq!(effect, Some(Effect::ReloadInit));
    }

    #[test]
    fn builtin_effect_is_appended_after_pending_effects() {
        use crate::dispatch::run_named;
        use alloc::vec;

        let pending = vec![
            Effect::RunLua {
                name: "pending".into(),
            },
            Effect::RunLua {
                name: "pending2".into(),
            },
        ];
        let (_, fx) = run_named(Editor::default(), "reload-init", pending.clone());
        assert_eq!(
            fx,
            [pending[0].clone(), pending[1].clone(), Effect::ReloadInit]
        );
    }

    #[test]
    fn builtins_are_strictly_sorted_without_duplicates() {
        for window in BUILTINS.windows(2) {
            assert!(
                window[0].0 < window[1].0,
                "BUILTINS out of order or duplicate: '{}' >= '{}'",
                window[0].0,
                window[1].0
            );
        }
    }

    #[test]
    fn builtin_lookup_and_membership_require_exact_names() {
        for (name, _) in BUILTINS {
            assert!(find(name).is_some(), "Failed to find builtin: {name}");
            assert!(is_builtin(name), "Not recognized as a builtin: {name}");
        }
        for name in [
            "",
            "forward",
            "Forward-char",
            "forward-char ",
            "nonexistent-command",
        ] {
            assert!(find(name).is_none(), "Unexpected handler: {name:?}");
            assert!(!is_builtin(name), "Unexpected builtin: {name:?}");
        }
    }
}
