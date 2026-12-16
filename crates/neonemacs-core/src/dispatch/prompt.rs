//! Minibuffer prompt key handling, M-x completions, and command submission (§4, §12).

use super::{command, run_named_effect};
use crate::buffer::{Buffer, SCRATCH_NAME};
use crate::commands::BUILTINS;
use crate::commands::basic::kill_buffer;
use crate::commands::file::{find_file, write_file};
use crate::commands::search::start_query_replace;
use crate::commands::shell_output::run_shell;
use crate::editor::{CANCEL_MESSAGE, Editor, Mode, Prompt, Purpose};
use crate::effect::Effect;
use crate::file::Backing;
use crate::keymap::{Code, Key};
use crate::{Doc, goto_line_offset};
use alloc::borrow::ToOwned;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

/// Matching built-in and registered Lua command names, sorted and deduplicated for `M-x`.
fn command_names<'a>(ed: &'a Editor, prefix: &str) -> Vec<&'a str> {
    let mut names: Vec<&str> = BUILTINS
        .iter()
        .map(|(n, _)| *n)
        .chain(ed.commands().iter().map(String::as_str))
        .filter(|name| name.starts_with(prefix))
        .collect();
    names.sort_unstable();
    names.dedup();
    names
}

fn candidates<'a>(ed: &'a Editor, purpose: &Purpose, input: &str) -> Vec<&'a str> {
    match purpose {
        Purpose::ExecuteCommand => command_names(ed, input),
        Purpose::SwitchBuffer | Purpose::KillBuffer => ed
            .buffers()
            .iter()
            .map(Buffer::name)
            .filter(|name| name.starts_with(input))
            .collect(),
        _ => Vec::new(),
    }
}

/// TAB: extends the input to the common prefix, or lists the candidates.
/// Returns the prompt and the message to show, if any.
fn complete(ed: &Editor, mut p: Prompt) -> (Prompt, Option<String>) {
    let input = p.input();
    let cands = candidates(ed, &p.purpose, &input);
    match cands.as_slice() {
        [] => (p, Some("No match".to_owned())),
        [name] => {
            (*name).clone_into(&mut p.before);
            p.after.clear();
            (p, None)
        }
        _ => {
            let common = common_prefix(&cands);
            if common.len() > input.len() {
                p.before = common;
                p.after.clear();
            }
            let show_keys = matches!(p.purpose, Purpose::ExecuteCommand);
            let list = cands
                .into_iter()
                .map(|name| {
                    if show_keys {
                        let keys = ed.keymap().keys_for(name).join(", ");
                        if !keys.is_empty() {
                            return format!("{name} ({keys})");
                        }
                    }
                    name.to_owned()
                })
                .collect::<Vec<String>>()
                .join("  ");
            (p, Some(list))
        }
    }
}

fn common_prefix(names: &[&str]) -> String {
    let Some((first, rest)) = names.split_first() else {
        return String::new();
    };
    let mut end = first.len();
    for n in rest {
        let shared: usize = first
            .chars()
            .zip(n.chars())
            .take_while(|(a, b)| a == b)
            .map(|(a, _)| a.len_utf8())
            .sum();
        end = end.min(shared);
    }
    first[..end].to_owned()
}

/// Keys inside a prompt: text edits the input, RET submits, C-g cancels, TAB completes.
#[must_use]
pub fn prompt_key(ed: Editor, mut p: Prompt, key: Key) -> (Editor, Option<Effect>) {
    if key.is_cancel() {
        let ed = ed.set_mode(Mode::normal()).set_message(CANCEL_MESSAGE);
        return (ed, None);
    }
    if key == Key::plain(Code::Enter) {
        let ed = ed.set_mode(Mode::normal()).clear_message();
        return submit(ed, p);
    }
    let mut note = None;
    if key == Key::plain(Code::Backspace) {
        p.before.pop();
    } else if key == Key::plain(Code::Tab) {
        (p, note) = complete(&ed, p);
    } else if key == Key::ctrl('b') || key == Key::plain(Code::Left) {
        if let Some(c) = p.before.pop() {
            p.after.insert(0, c);
        }
    } else if key == Key::ctrl('f') || key == Key::plain(Code::Right) {
        if !p.after.is_empty() {
            let c = p.after.remove(0);
            p.before.push(c);
        }
    } else if key == Key::ctrl('a') || key == Key::plain(Code::Home) {
        p.after = p.input();
        p.before.clear();
    } else if key == Key::ctrl('e') || key == Key::plain(Code::End) {
        p.before = p.input();
        p.after.clear();
    } else if key == Key::ctrl('d') {
        if !p.after.is_empty() {
            p.after.remove(0);
        }
    } else if let Some(c) = key.text() {
        p.before.push(c);
    }
    (ed.with_prompt(p, note), None)
}

fn submit(ed: Editor, p: Prompt) -> (Editor, Option<Effect>) {
    let input = p.input();
    match p.purpose {
        Purpose::ExecuteCommand => run_named_effect(ed, &input),
        Purpose::FindFile => find_file(ed, &input),
        Purpose::WriteFile => write_file(ed, &input),
        Purpose::SwitchBuffer => (switch_to_named(ed, &input), None),
        Purpose::KillBuffer => (kill_named(ed, &input), None),
        Purpose::GotoLine => (goto_line(ed, &input), None),
        Purpose::ShellCommand => {
            let effect = run_shell(&ed, &input);
            (ed, effect)
        }
        Purpose::QueryFrom { kind } => {
            if input.is_empty() {
                (ed.set_message("Query replace needs a pattern"), None)
            } else {
                let label = format!("Query replace {input} with: ");
                (
                    ed.open_prompt(&label, Purpose::QueryTo { kind, from: input }),
                    None,
                )
            }
        }
        Purpose::QueryTo { kind, from } => {
            let (ed, ()) = command(ed, |ed| (start_query_replace(ed, &from, &input, kind), ()));
            (ed, None)
        }
    }
}

fn switch_to_named(ed: Editor, name: &str) -> Editor {
    if name.is_empty() {
        return ed;
    }
    let found = ed.buffers().find_named(name).map(Buffer::id);
    if let Some(id) = found {
        ed.switch_to(id)
    } else {
        let (ed, id) = if name == SCRATCH_NAME {
            ed.add_scratch()
        } else {
            ed.add_buffer(name, Doc::default(), Backing::None)
        };
        ed.switch_to(id)
    }
}

fn kill_named(ed: Editor, name: &str) -> Editor {
    let id = if name.is_empty() {
        Some(ed.window().buffer)
    } else {
        ed.buffers().find_named(name).map(Buffer::id)
    };
    match id {
        Some(id) => kill_buffer(ed, id),
        None => ed.set_message(format!("No buffer named {name}")),
    }
}

fn goto_line(ed: Editor, input: &str) -> Editor {
    let Ok(n) = input.trim().parse::<usize>() else {
        return ed.set_message(format!("Not a line number: {input}"));
    };
    let pos = goto_line_offset(ed.buffer().text(), n);
    ed.move_point(pos)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{keys, typ};
    use crate::width::Metrics;

    #[test]
    fn mx_completes_and_cancels_on_ctrl_g_and_esc() {
        for cancel in ["C-g", "ESC"] {
            let ed = keys(Editor::default(), "M-x");
            assert!(matches!(ed.mode(), Mode::Prompt(_)));
            let ed = typ(ed, "for");
            let ed = keys(ed, "TAB");
            assert!(matches!(ed.mode(), Mode::Prompt(p) if p.input() == "forward-char"));
            let ed = keys(ed, cancel);
            assert_eq!(ed.mode(), &Mode::normal());
            assert_eq!(ed.message(), "Quit");
        }
    }

    #[test]
    fn mx_lists_candidates_with_their_keys() {
        let ed = Editor::default().register_command("undo-extra");
        let ed = keys(typ(keys(ed, "M-x"), "und"), "TAB");
        assert_eq!(prompt_of(&ed).input(), "undo");
        assert_eq!(ed.message(), "undo (C-_)  undo-extra");
    }

    #[test]
    fn common_prefix_edge_cases() {
        assert_eq!(common_prefix(&[]), "");
        assert_eq!(common_prefix(&["only"]), "only");
        assert_eq!(common_prefix(&["abc", "xyz"]), "");
        assert_eq!(
            common_prefix(&["prefix_a", "prefix_b", "prefix_c"]),
            "prefix_"
        );
        assert_eq!(common_prefix(&["short", "shorthand"]), "short");
        assert_eq!(common_prefix(&["가나다라", "가나다마"]), "가나다");
        assert_eq!(common_prefix(&["가나", "각"]), "");
        assert_eq!(common_prefix(&["🦀rust", "🦀ruby"]), "🦀ru");
    }

    #[test]
    fn completion_multi_candidate_and_no_match() {
        let ed = Editor::default();
        let p = Prompt {
            label: "M-x ".into(),
            before: "is".into(),
            after: String::new(),
            purpose: Purpose::ExecuteCommand,
        };
        let (p, note) = complete(&ed, p);
        assert_eq!(p.input(), "isearch-");
        let note = note.expect("should produce candidates note");
        assert!(note.contains("isearch-forward"));
        assert!(note.contains("isearch-backward"));

        let p_none = Prompt {
            label: "M-x ".into(),
            before: "nonexistent_command_prefix".into(),
            after: String::new(),
            purpose: Purpose::ExecuteCommand,
        };
        let (p_none, note_none) = complete(&ed, p_none);
        assert_eq!(p_none.input(), "nonexistent_command_prefix");
        assert_eq!(note_none.as_deref(), Some("No match"));

        let (ed, _) = ed.add_buffer("alpha_1", Doc::default(), Backing::None);
        let (ed, _) = ed.add_buffer("alpha_2", Doc::default(), Backing::None);
        let p_buf = Prompt {
            label: "Switch to buffer: ".into(),
            before: "alph".into(),
            after: String::new(),
            purpose: Purpose::SwitchBuffer,
        };
        let (p_buf, note_buf) = complete(&ed, p_buf);
        assert_eq!(p_buf.input(), "alpha_");
        let note_buf = note_buf.expect("should produce buffer candidates note");
        assert!(note_buf.contains("alpha_1"));
        assert!(note_buf.contains("alpha_2"));
    }

    #[test]
    fn completions_includes_registered_lua_commands() {
        let ed = Editor::default()
            .register_command("forward-word")
            .register_command("fill-paragraph");
        assert_eq!(command_names(&ed, "fill-"), ["fill-paragraph"]);

        let all = command_names(&ed, "");
        assert!(all.contains(&"forward-word"));
        assert!(all.contains(&"fill-paragraph"));
        assert!(all.contains(&"kill-region"));
    }

    fn prompt_of(ed: &Editor) -> Prompt {
        match ed.mode() {
            Mode::Prompt(p) => p.clone(),
            other => panic!("not a prompt: {other:?}"),
        }
    }

    #[test]
    fn prompt_inline_editing_moves_inserts_and_deletes_at_cursor() {
        let ed = keys(Editor::default(), "M-x");
        let ed = keys(ed, "a b c");
        let ed = keys(ed, "C-b C-b");
        let p = prompt_of(&ed);
        assert_eq!((p.before.as_str(), p.after.as_str()), ("a", "bc"));
        let ed = keys(ed, "x");
        assert_eq!(prompt_of(&ed).input(), "axbc");
        let ed = keys(ed, "C-d");
        assert_eq!(prompt_of(&ed).input(), "axc");
        let ed = keys(ed, "DEL");
        assert_eq!(prompt_of(&ed).input(), "ac");
        let ed = keys(ed, "C-a");
        assert_eq!(prompt_of(&ed).before, "");
        let ed = keys(ed, "C-d C-e");
        let p = prompt_of(&ed);
        assert_eq!((p.before.as_str(), p.after.as_str()), ("c", ""));
        assert_eq!(ed.message(), "M-x c");
    }

    #[test]
    fn prompt_cursor_stops_at_both_ends_and_handles_hangul() {
        let ed = keys(Editor::default(), "M-x");
        let ed = typ(ed, "가나");
        let ed = keys(ed, "left left left right");
        let p = prompt_of(&ed);
        assert_eq!((p.before.as_str(), p.after.as_str()), ("가", "나"));
        let ed = keys(ed, "right right C-d");
        assert_eq!(prompt_of(&ed).input(), "가나");
        assert_eq!(
            prompt_of(&ed).cursor_width(Metrics::new(core::num::NonZeroU8::new(8).unwrap(), false)),
            8
        );
    }

    #[test]
    fn switching_to_a_missing_scratch_makes_the_protected_one() {
        let (ed, id) = Editor::default().add_buffer("other", Doc::default(), Backing::None);
        let ed = switch_to_named(ed, "other");
        let ed = kill_named(ed, "*scratch*");
        let ed = switch_to_named(ed, "*scratch*");
        let found = ed.buffers().find_by_name("*scratch*").unwrap();
        assert!(found.backing().is_scratch());
        assert_ne!(found.id(), id);
    }

    #[test]
    fn switching_prefers_the_buffer_without_a_file_among_equal_names() {
        use crate::file::{DiskState, FilePath};
        let path = FilePath::resolve("", "*init-log*");
        let (ed, file) = Editor::default().add_buffer(
            "*init-log*",
            Doc::default(),
            Backing::File {
                path,
                disk: DiskState::Unknown,
            },
        );
        let ed = switch_to_named(ed, "*init-log*");
        assert_eq!(ed.window().buffer, file);

        let (ed, log) = ed.add_buffer("*init-log*", Doc::default(), Backing::None);
        let p = Prompt {
            label: "Switch to buffer: ".into(),
            before: "*init".into(),
            after: "-log*".into(),
            purpose: Purpose::SwitchBuffer,
        };
        let (p, note) = complete(&ed, p);
        assert_eq!((p.before.as_str(), p.after.as_str()), ("*init", "-log*"));
        assert_eq!(note.as_deref(), Some("*init-log*  *init-log*"));

        let ed = switch_to_named(ed, "*init-log*");
        assert_eq!(ed.window().buffer, log);

        let ed = kill_named(ed, "*init-log*");
        assert!(ed.buffers().iter().all(|b| b.id() != log));
        assert!(ed.buffers().iter().any(|b| b.id() == file));
    }

    #[test]
    fn prompt_completion_replaces_whole_input_and_moves_cursor_to_end() {
        let ed = typ(keys(Editor::default(), "M-x"), "kill-reg");
        let ed = keys(ed, "C-b");
        let ed = keys(ed, "TAB");
        let p = prompt_of(&ed);
        assert_eq!((p.before.as_str(), p.after.as_str()), ("kill-region", ""));
    }
}
