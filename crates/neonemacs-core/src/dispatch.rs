//! Key interpretation and command dispatching (§3, §4).
//! Decouples routing and command execution lifecycle from Editor state management.

use crate::editor::{CANCEL_MESSAGE, Confirm, Editor, Mode};
use crate::effect::{Effect, Effects};
use crate::keymap::{Key, KeyAliases, Prefix, ReservedKey};
use crate::{LastCommand, commands};
use alloc::borrow::ToOwned;
use alloc::format;

/// Handles one key press: resolves prefixes, then runs a bound command or inserts text.
#[must_use]
pub fn handle_key(ed: Editor, key: Key, fx: Effects) -> (Editor, Effects) {
    match ed.mode() {
        Mode::Normal { prefix } => {
            let prefix = *prefix;
            handle_normal_key(ed, prefix, key, fx)
        }
        Mode::Confirm { kind, text } => {
            let kind = kind.clone();
            let text = text.clone();
            answer(ed, kind, &text, key, fx)
        }
        Mode::Isearch(_) => commands::isearch_key(ed, key, fx),
        Mode::QueryReplace(_) => (commands::query_key(ed, key), fx),
        Mode::Prompt(_) => commands::prompt_key(ed, key, fx),
    }
}

/// The answer character a key means: an alias wins, else the character itself, then ASCII case
/// folds. Used only where a modal question is answered, never for self-insert (I-27, I-29).
#[must_use]
pub fn answer_char(aliases: &KeyAliases, key: Key) -> Option<char> {
    let c = key.text()?;
    let folded = {
        let mut lower = c.to_lowercase();
        lower.next().filter(|_| lower.next().is_none())
    };
    Some(
        aliases
            .get(c)
            .or_else(|| folded.and_then(|l| aliases.get(l)))
            .unwrap_or(c)
            .to_ascii_lowercase(),
    )
}

/// Answers a yes-or-no question. `y` confirms; `n`, `C-g`, and `Esc` cancel. Any other key
/// leaves the question open and repeats it (I-27).
#[must_use]
pub fn answer(
    mut ed: Editor,
    kind: Confirm,
    text: &str,
    key: Key,
    fx: Effects,
) -> (Editor, Effects) {
    let choice = answer_char(ed.key_aliases(), key);
    if choice == Some('y') {
        ed = ed.set_mode(Mode::normal());
        let (ed, fx) = commands::confirmed(ed, kind, fx);
        return (ed.next_pending_recovery(), fx);
    }
    if choice == Some('n') {
        ed = ed.set_mode(Mode::normal()).set_message(CANCEL_MESSAGE);
        let (ed, fx) = commands::declined(ed, kind, fx);
        return (ed.next_pending_recovery(), fx);
    }
    ed = if key.is_cancel() {
        ed.set_mode(Mode::normal())
            .set_message(CANCEL_MESSAGE)
            .next_pending_recovery()
    } else {
        ed.set_message(format!("Please answer y or n. {text}"))
    };
    (ed, fx)
}

/// Resolves prefix keys, looks up bindings, and either dispatches a command or self-inserts.
pub fn handle_normal_key(
    mut ed: Editor,
    prefix: Prefix,
    key: Key,
    fx: Effects,
) -> (Editor, Effects) {
    ed = ed.set_mode(Mode::normal());
    let keys = match prefix.lookup_key(key) {
        Ok(keys) => keys,
        Err(ReservedKey::Cancel) => {
            return (ed.deactivate_mark().set_message(CANCEL_MESSAGE), fx);
        }
        Err(ReservedKey::Prefix(prefix)) => return (ed.set_mode(Mode::Normal { prefix }), fx),
    };
    // An explicit binding wins; plain text never falls back through an alias (I-29).
    let binding = ed.keymap().lookup(&keys).or_else(|| {
        if prefix == Prefix::None && key.text().is_some() {
            return None;
        }
        ed.keymap()
            .lookup(&prefix.sequence(ed.key_aliases().rewrite(key)?))
    });
    if let Some(name) = binding.map(str::to_owned) {
        run_named(ed, &name, fx)
    } else if let (Prefix::None, Some(c)) = (prefix, key.text()) {
        let (ed, ()) = command(ed, |ed| (ed.self_insert(c), ()));
        (ed, fx)
    } else {
        ed = ed.set_message(format!("{} is undefined", keys.describe()));
        (ed, fx)
    }
}

/// Runs the command `name`. A built-in runs now. Any other name is sent to Lua as `RunLua`;
/// its result comes back as `LuaDone`.
#[must_use]
pub fn run_named(ed: Editor, name: &str, mut fx: Effects) -> (Editor, Effects) {
    let ed = if matches!(ed.last(), LastCommand::Insert { .. }) {
        ed.boundary()
    } else {
        ed
    };
    if let Some(run) = commands::find(name) {
        let (ed, effect) = command(ed, run);
        fx.extend(effect);
        (ed, fx)
    } else {
        let ed = ed.begin_command();
        fx.push(Effect::RunLua {
            name: name.to_owned(),
        });
        (ed, fx)
    }
}

/// Runs a synchronous command without passing pending effects to it.
/// `end_command` closes the undo group unless the command was an insert.
pub fn command<T>(ed: Editor, run: impl FnOnce(Editor) -> (Editor, T)) -> (Editor, T) {
    let (ed, output) = run(ed.begin_command());
    (ed.end_command(), output)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::editor::Confirm;
    use crate::keymap::{AliasTarget, Code};
    use crate::test_support::{press, text, typ};

    fn asking() -> Editor {
        let ed = typ(Editor::default(), "x");
        let id = ed.window().buffer;
        ed.confirm(Confirm::KillModified(id), "Kill? (y or n)")
    }

    fn hangul() -> Editor {
        Editor::default()
            .with_keymap(|k| k.bind_str("C-x b", "switch-to-buffer").unwrap())
            .with_key_aliases(|a| {
                a.alias('ㅠ', AliasTarget::parse("b").unwrap())
                    .alias('ㅌ', AliasTarget::parse("x").unwrap())
            })
    }

    #[test]
    fn command_returns_its_effect_and_closes_the_undo_group() {
        let (ed, ()) = command(Editor::default(), |ed| (ed.insert_at(0, b"a"), ()));
        let (ed, effect) = command(ed, |ed| (ed.insert_at(1, b"b"), Some(Effect::ReloadInit)));

        assert_eq!(effect, Some(Effect::ReloadInit));
        assert_eq!(text(&ed), "ab");
        assert_eq!(text(&press(ed, Key::ctrl('/'))), "a");
    }

    #[test]
    fn answer_folds_case() {
        for c in ['y', 'Y'] {
            let ed = press(asking(), Key::plain(Code::Char(c)));
            assert_eq!(ed.mode(), &Mode::normal(), "{c}");
            assert_eq!(text(&ed), "", "{c} confirms: the modified buffer is killed");
        }
        for c in ['n', 'N'] {
            let ed = press(asking(), Key::plain(Code::Char(c)));
            assert_eq!(ed.mode(), &Mode::normal(), "{c}");
            assert_eq!(text(&ed), "x", "{c} cancels");
            assert_eq!(ed.message(), "Quit");
        }
    }

    #[test]
    fn answer_uses_aliases_and_core_has_none_by_default() {
        let jamo = asking().with_key_aliases(|a| {
            a.alias('ㅛ', AliasTarget::parse("y").unwrap())
                .alias('ㅜ', AliasTarget::parse("n").unwrap())
        });
        let ed = press(jamo.clone(), Key::plain(Code::Char('ㅛ')));
        assert_eq!(text(&ed), "", "aliased ㅛ confirms");
        let ed = press(jamo, Key::plain(Code::Char('ㅜ')));
        assert_eq!(text(&ed), "x", "aliased ㅜ cancels");
        assert_eq!(ed.message(), "Quit");
        let ed = press(asking(), Key::plain(Code::Char('ㅛ')));
        assert!(
            matches!(ed.mode(), Mode::Confirm { .. }),
            "no alias, no answer"
        );
    }

    #[test]
    fn alias_matches_the_uppercase_form() {
        let ed = asking().with_key_aliases(|a| a.alias('н', AliasTarget::parse("y").unwrap()));
        let ed = press(ed, Key::plain(Code::Char('Н')));
        assert_eq!(text(&ed), "", "Н confirms through the н alias");
    }

    #[test]
    fn alias_to_an_uppercase_target_still_answers() {
        let ed = asking().with_key_aliases(|a| a.alias('ㅛ', AliasTarget::parse("Y").unwrap()));
        let ed = press(ed, Key::plain(Code::Char('ㅛ')));
        assert_eq!(text(&ed), "", "the answer folds to y");

        let ed = asking().with_key_aliases(|a| a.alias('ㅃ', AliasTarget::parse("Q").unwrap()));
        let ed = press(ed, Key::plain(Code::Char('ㅃ')));
        assert_eq!(
            ed.message(),
            "Please answer y or n. Kill? (y or n)",
            "q is no yes/no answer"
        );
    }

    #[test]
    fn alias_does_not_change_self_insert() {
        let ed =
            Editor::default().with_key_aliases(|a| a.alias('ㅛ', AliasTarget::parse("y").unwrap()));
        assert_eq!(text(&typ(ed, "ㅛ")), "ㅛ", "I-29");
    }

    #[test]
    fn ctl_x_prefix_resolves_through_an_alias() {
        let ed = press(
            press(hangul(), Key::ctrl('x')),
            Key::plain(Code::Char('ㅠ')),
        );
        assert!(
            matches!(ed.mode(), Mode::Prompt(_)),
            "C-x ㅠ ran switch-to-buffer"
        );
    }

    #[test]
    fn meta_resolves_through_an_alias_after_esc_and_alt() {
        let ed = press(
            press(hangul(), Key::plain(Code::Esc)),
            Key::plain(Code::Char('ㅌ')),
        );
        assert!(matches!(ed.mode(), Mode::Prompt(_)), "Esc ㅌ ran M-x");
        let ed = press(hangul(), Key::plain(Code::Char('ㅌ')).with_meta());
        assert!(matches!(ed.mode(), Mode::Prompt(_)), "Alt+ㅌ ran M-x");

        let ed = hangul()
            .with_keymap(|km| km.bind_str("C-M-g", "execute-extended-command").unwrap())
            .with_key_aliases(|a| a.alias('ㅎ', AliasTarget::parse("g").unwrap()));
        let ed = press(press(ed, Key::plain(Code::Esc)), Key::ctrl('ㅎ'));
        assert!(matches!(ed.mode(), Mode::Prompt(_)), "Esc C-ㅎ ran C-M-g");
    }

    #[test]
    fn prefixed_escape_can_run_a_command_but_ctrl_g_cancels() {
        let ed = Editor::default()
            .with_keymap(|km| km.bind_str("C-x ESC", "execute-extended-command").unwrap());
        let pending = press(ed, Key::ctrl('x'));
        let cancelled = press(pending.clone(), Key::ctrl('g'));
        assert_eq!(cancelled.mode(), &Mode::normal());
        assert_eq!(cancelled.message(), CANCEL_MESSAGE);
        let ran = press(pending, Key::plain(Code::Esc));
        assert!(matches!(ran.mode(), Mode::Prompt(_)));
    }

    #[test]
    fn explicit_binding_wins_over_the_alias() {
        let ed = hangul().with_keymap(|k| k.bind_str("C-x ㅠ", "undo").unwrap());
        let ed = press(press(ed, Key::ctrl('x')), Key::plain(Code::Char('ㅠ')));
        assert_eq!(
            ed.mode(),
            &Mode::normal(),
            "the explicit C-x ㅠ ran, not C-x b"
        );
    }

    #[test]
    fn unbound_alias_reports_the_original_key() {
        let ed = press(
            press(hangul(), Key::ctrl('x')),
            Key::plain(Code::Char('ㅊ')),
        );
        assert_eq!(ed.message(), "C-x ㅊ is undefined");
        let ed = hangul().with_key_aliases(|a| a.alias('ㅊ', AliasTarget::parse("c").unwrap()));
        let ed = press(press(ed, Key::ctrl('x')), Key::plain(Code::Char('ㅊ')));
        assert_eq!(ed.message(), "C-x ㅊ is undefined", "target unbound too");
    }

    #[test]
    fn alias_is_ignored_for_plain_text_after_a_failed_lookup() {
        let ed = hangul().with_keymap(|k| k.bind_str("b", "undo").unwrap());
        assert_eq!(text(&typ(ed, "ㅠ")), "ㅠ", "I-29: no lookup for plain text");
    }

    #[test]
    fn answer_cancels_on_esc_and_ctrl_g_with_one_message() {
        for key in [Key::plain(Code::Esc), Key::ctrl('g')] {
            let ed = press(asking(), key);
            assert_eq!(ed.mode(), &Mode::normal());
            assert_eq!(text(&ed), "x");
            assert_eq!(ed.message(), "Quit");
        }
    }

    #[test]
    fn other_keys_keep_the_question_and_say_so() {
        for key in [Key::plain(Code::Enter), Key::plain(Code::Char('x'))] {
            let ed = press(asking(), key);
            assert!(matches!(ed.mode(), Mode::Confirm { .. }));
            assert_eq!(ed.message(), "Please answer y or n. Kill? (y or n)");
            // A second wrong key does not stack the hint.
            let ed = press(ed, Key::plain(Code::Char('z')));
            assert_eq!(ed.message(), "Please answer y or n. Kill? (y or n)");
        }
    }
}
