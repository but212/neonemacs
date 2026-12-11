//! Keys, their normalization from the terminal (I-12), the key-string parser,
//! and the survival-set bindings (§3).

use alloc::borrow::ToOwned;
use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Code {
    Char(char),
    Enter,
    Tab,
    Backspace,
    Esc,
    Left,
    Right,
    Up,
    Down,
    Home,
    End,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Key {
    pub code: Code,
    pub ctrl: bool,
    pub meta: bool,
}

impl Key {
    #[must_use]
    pub const fn plain(code: Code) -> Self {
        Self {
            code,
            ctrl: false,
            meta: false,
        }
    }

    #[must_use]
    pub const fn ctrl(c: char) -> Self {
        let code = match c.to_ascii_lowercase() {
            '_' | '/' | '7' => Code::Char('_'),
            other => Code::Char(other),
        };
        Self {
            code,
            ctrl: true,
            meta: false,
        }
    }

    #[must_use]
    pub const fn is_cancel(self) -> bool {
        matches!(
            self,
            Self {
                code: Code::Char('g'),
                ctrl: true,
                meta: false
            } | Self {
                code: Code::Esc,
                ctrl: false,
                meta: false
            }
        )
    }

    #[must_use]
    pub const fn with_meta(self) -> Self {
        Self { meta: true, ..self }
    }

    /// The character this key inserts, if it is plain text.
    #[must_use]
    pub const fn text(self) -> Option<char> {
        match (self.code, self.ctrl, self.meta) {
            (Code::Char(c), false, false) => Some(c),
            (Code::Enter, false, false) => Some('\n'),
            (Code::Tab, false, false) => Some('\t'),
            _ => None,
        }
    }

    /// Emacs-style name, such as `C-x` or `M-x`.
    #[must_use]
    pub fn describe(self) -> String {
        let mut s = String::new();
        if self.ctrl {
            s.push_str("C-");
        }
        if self.meta {
            s.push_str("M-");
        }
        s.push_str(match self.code {
            Code::Char(' ') => "SPC",
            Code::Char(c) => return format!("{s}{c}"),
            Code::Enter => "RET",
            Code::Tab => "TAB",
            Code::Backspace => "DEL",
            Code::Esc => "ESC",
            Code::Left => "left",
            Code::Right => "right",
            Code::Up => "up",
            Code::Down => "down",
            Code::Home => "home",
            Code::End => "end",
        });
        s
    }
}

/// Returns the character in `s` when `s` is a single Unicode scalar value.
#[must_use]
pub fn parse_single_char(s: &str) -> Option<char> {
    let mut chars = s.chars();
    match (chars.next(), chars.next()) {
        (Some(c), None) => Some(c),
        _ => None,
    }
}

/// Parses key tokens such as `"C-x C-f"`, `"M-x"`, `"C-SPC"`, or `"left"`.
///
/// # Errors
/// Returns an error message if any token cannot be recognized as a valid key.
#[cfg(test)]
pub fn parse_keys(s: &str) -> Result<Vec<Key>, String> {
    s.split_whitespace().map(parse_key).collect()
}

/// A single key or a key following `C-x`, not necessarily bindable (I-12).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum KeySeq {
    Single(Key),
    CtlX(Key),
}

impl KeySeq {
    #[must_use]
    pub fn describe(self) -> String {
        match self {
            Self::Single(key) => key.describe(),
            Self::CtlX(key) => format!("C-x {}", key.describe()),
        }
    }
}

/// Key prefix waiting for its second key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Prefix {
    None,
    CtlX,
    Meta,
}

pub(crate) enum ReservedKey {
    Cancel,
    Prefix(Prefix),
}

impl Prefix {
    pub(crate) fn lookup_key(self, key: Key) -> Result<KeySeq, ReservedKey> {
        if key == Key::ctrl('g') {
            return Err(ReservedKey::Cancel);
        }
        match self {
            Self::None if key == Key::ctrl('x') => Err(ReservedKey::Prefix(Self::CtlX)),
            Self::None if key == Key::plain(Code::Esc) => Err(ReservedKey::Prefix(Self::Meta)),
            _ => Ok(self.sequence(key)),
        }
    }

    /// Forms a lookup key without interpreting a rewritten alias as a fresh key event.
    pub(crate) const fn sequence(self, key: Key) -> KeySeq {
        match self {
            Self::None => KeySeq::Single(key),
            Self::CtlX => KeySeq::CtlX(key),
            Self::Meta => KeySeq::Single(key.with_meta()),
        }
    }
}

/// A key sequence that normal-mode dispatch does not reserve for cancellation or a prefix (I-12).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BindableKeySeq(KeySeq);

impl TryFrom<KeySeq> for BindableKeySeq {
    type Error = String;

    fn try_from(seq: KeySeq) -> Result<Self, Self::Error> {
        let (prefix, key) = match seq {
            KeySeq::Single(key) => (Prefix::None, key),
            KeySeq::CtlX(key) => (Prefix::CtlX, key),
        };
        prefix
            .lookup_key(key)
            .map(Self)
            .map_err(|_| format!("reserved key sequence: '{}'", seq.describe()))
    }
}

/// Parses a single key or C-x two-key sequence (I-12), including reserved sequences.
///
/// # Errors
/// Returns an error message if `s` is empty, contains unrecognized keys, or is an unsupported sequence.
pub fn parse_key_seq(s: &str) -> Result<KeySeq, String> {
    let mut keys = s.split_whitespace().map(parse_key);
    let Some(first) = keys.next().transpose()? else {
        return Err("empty key sequence".to_owned());
    };
    let Some(second) = keys.next().transpose()? else {
        return Ok(KeySeq::Single(first));
    };
    let extra = keys.next().transpose()?.is_some();
    // Preserve token errors even in a sequence that has too many keys.
    for key in keys {
        key?;
    }
    if first == Key::ctrl('x') && !extra {
        Ok(KeySeq::CtlX(second))
    } else {
        Err(format!(
            "unsupported key binding: '{s}' (only single keys or C-x prefix supported)"
        ))
    }
}

/// Parses a single key token such as `"C-x"`, `"M-x"`, `"C-SPC"`, or `"left"`.
///
/// # Errors
/// Returns an error message if `tok` cannot be recognized as a valid key.
pub fn parse_key(tok: &str) -> Result<Key, String> {
    let mut rest = tok;
    let mut ctrl = false;
    let mut meta = false;
    loop {
        if let Some(r) = rest.strip_prefix("C-") {
            ctrl = true;
            rest = r;
        } else if let Some(r) = rest.strip_prefix("M-") {
            meta = true;
            rest = r;
        } else {
            break;
        }
    }
    let code = match rest {
        "SPC" => Code::Char(' '),
        "RET" => Code::Enter,
        "TAB" => Code::Tab,
        "DEL" => Code::Backspace,
        "ESC" => Code::Esc,
        "left" => Code::Left,
        "right" => Code::Right,
        "up" => Code::Up,
        "down" => Code::Down,
        "home" => Code::Home,
        "end" => Code::End,
        _ => match parse_single_char(rest) {
            Some(c) => Code::Char(c),
            None => return Err(format!("unknown key: {tok}")),
        },
    };
    let key = match (code, ctrl) {
        (Code::Char(c), true) => make_key(c, true, meta),
        (_, true) => return Err(format!("C- cannot apply to: {tok}")),
        (_, false) => {
            let base = Key::plain(code);
            if meta { base.with_meta() } else { base }
        }
    };
    Ok(key)
}

const fn make_key(c: char, ctrl: bool, meta: bool) -> Key {
    let base = if ctrl {
        Key::ctrl(c)
    } else {
        Key::plain(Code::Char(c))
    };
    if meta { base.with_meta() } else { base }
}

/// One ASCII graphic character (`!`..=`~`): what a key alias stands for (I-48).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AliasTarget(char);

impl AliasTarget {
    #[must_use]
    pub const fn char(self) -> char {
        self.0
    }

    /// Parses an alias target from its character.
    ///
    /// # Errors
    /// Returns a message unless `s` is exactly one ASCII graphic character.
    pub fn parse(s: &str) -> Result<Self, String> {
        match parse_single_char(s) {
            Some(c) if c.is_ascii_graphic() => Ok(Self(c)),
            _ => Err(format!(
                "alias target must be one ASCII graphic character: '{s}'"
            )),
        }
    }
}

/// Characters typed in another layout that stand for an ASCII key. Empty by default (I-48).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct KeyAliases(BTreeMap<char, AliasTarget>);

impl KeyAliases {
    /// Makes `from` mean `to`, replacing any earlier alias for `from`.
    #[must_use]
    pub fn alias(mut self, from: char, to: AliasTarget) -> Self {
        self.0.insert(from, to);
        self
    }

    /// Removes the alias for `from`. An absent alias is a no-op.
    #[must_use]
    pub fn unalias(mut self, from: char) -> Self {
        self.0.remove(&from);
        self
    }

    /// The character `c` stands for, by exact match.
    #[must_use]
    pub fn get(&self, c: char) -> Option<char> {
        self.0.get(&c).map(|t| t.char())
    }

    /// `key` with its character replaced by its alias, modifiers kept. `None` when `key` is not
    /// a character key or its character has no alias.
    #[must_use]
    pub fn rewrite(&self, key: Key) -> Option<Key> {
        let Code::Char(c) = key.code else {
            return None;
        };
        let to = self.get(c)?;
        Some(make_key(to, key.ctrl, key.meta))
    }
}

/// Maps key sequences to command names.
#[derive(Debug, Default, Clone)]
pub struct Keymap {
    bindings: BTreeMap<KeySeq, String>,
}

impl Keymap {
    #[must_use]
    pub fn bind(mut self, keys: BindableKeySeq, name: &str) -> Self {
        self.bindings.insert(keys.0, name.to_owned());
        self
    }

    /// Binds `keys` parsed from string notation to command `name`.
    ///
    /// # Errors
    /// Returns an error message if the notation cannot be parsed or the sequence is reserved.
    pub fn bind_str(self, keys: &str, name: &str) -> Result<Self, String> {
        Ok(self.bind(parse_key_seq(keys)?.try_into()?, name))
    }

    #[must_use]
    pub fn unbind(mut self, keys: &KeySeq) -> Self {
        self.bindings.remove(keys);
        self
    }

    /// Key sequences bound to `name`, for display.
    #[must_use]
    pub fn keys_for(&self, name: &str) -> Vec<String> {
        let mut keys: Vec<String> = self
            .bindings
            .iter()
            .filter(|(_, n)| n.as_str() == name)
            .map(|(seq, _)| seq.describe())
            .collect();
        keys.sort();
        keys
    }

    pub fn lookup(&self, keys: &KeySeq) -> Option<&str> {
        self.bindings.get(keys).map(String::as_str)
    }

    /// The survival set (§3), plus `M-x` (§4).
    ///
    /// # Panics
    /// Panics if a static survival key sequence is invalid or reserved.
    #[must_use]
    pub fn survival() -> Self {
        let mut map = Self::default();
        let bindings = [
            ("C-x C-f", "find-file"),
            ("C-x C-s", "save-buffer"),
            ("C-x C-c", "save-buffers-kill-emacs"),
            ("C-f", "forward-char"),
            ("C-b", "backward-char"),
            ("C-n", "next-line"),
            ("C-p", "previous-line"),
            ("C-a", "move-beginning-of-line"),
            ("C-e", "move-end-of-line"),
            ("right", "forward-char"),
            ("left", "backward-char"),
            ("down", "next-line"),
            ("up", "previous-line"),
            ("home", "move-beginning-of-line"),
            ("end", "move-end-of-line"),
            ("DEL", "delete-backward-char"),
            ("C-d", "delete-char"),
            ("C-w", "kill-region"),
            ("M-w", "kill-ring-save"),
            ("C-y", "yank"),
            ("C-/", "undo"),
            ("C-_", "undo"),
            ("C-s", "isearch-forward"),
            ("M-x", "execute-extended-command"),
        ];
        for (keys, name) in bindings {
            map = map
                .bind_str(keys, name)
                .expect("survival keys are bindable");
        }
        map
    }
}

#[cfg(test)]
mod tests {
    use alloc::string::ToString;
    use alloc::vec;

    use super::*;

    #[test]
    fn parses_sequences_and_rejects_garbage() {
        assert_eq!(
            parse_keys("C-x C-f").unwrap(),
            vec![
                Key {
                    code: Code::Char('x'),
                    ctrl: true,
                    meta: false
                },
                Key {
                    code: Code::Char('f'),
                    ctrl: true,
                    meta: false
                }
            ]
        );
        assert!(parse_keys("C-left").is_err());
        assert!(parse_keys("nope").is_err());
        assert!(parse_key_seq("").is_err());
        assert!(parse_key_seq("a b").is_err());
        assert!(parse_key_seq("C-x C-f C-s").is_err());
    }

    #[test]
    fn reserved_keys_parse_but_cannot_be_bound() {
        for notation in ["C-g", "ESC", "C-x", "C-x C-g"] {
            assert!(parse_key_seq(notation).is_ok());
            assert!(
                Keymap::default().bind_str(notation, "undo").is_err(),
                "{notation}"
            );
        }
        for notation in ["C-x ESC", "C-x C-x", "C-M-g", "M-ESC"] {
            let seq = parse_key_seq(notation).unwrap();
            let map = Keymap::default().bind_str(notation, "undo").unwrap();
            assert_eq!(map.lookup(&seq), Some("undo"), "{notation}");
        }
    }

    #[test]
    fn survival_bindings_resolve() {
        let map = Keymap::survival();
        assert_eq!(
            map.lookup(&parse_key_seq("C-x C-s").unwrap()),
            Some("save-buffer")
        );
        assert_eq!(map.lookup(&parse_key_seq("C-_").unwrap()), Some("undo"));
        assert_eq!(map.lookup(&parse_key_seq("C-/").unwrap()), Some("undo"));
    }

    #[test]
    fn unbind_removes_existing_and_ignores_missing() {
        let map = Keymap::survival();
        let existing = parse_key_seq("C-x C-s").unwrap();
        assert_eq!(map.lookup(&existing), Some("save-buffer"));
        assert_eq!(map.clone().unbind(&existing).lookup(&existing), None);

        let missing = parse_key_seq("C-k").unwrap();
        assert_eq!(map.lookup(&missing), None);
        assert_eq!(map.unbind(&missing).lookup(&missing), None);
    }

    fn target(s: &str) -> AliasTarget {
        AliasTarget::parse(s).unwrap()
    }

    #[test]
    fn alias_target_parses_one_ascii_graphic_character() {
        for ok in ["a", "Z", "!", "~", "0"] {
            assert_eq!(AliasTarget::parse(ok).unwrap().char().to_string(), ok);
        }
        for bad in ["", "ab", " ", "ㅛ", "\x7f", "\n", "é"] {
            assert!(AliasTarget::parse(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn key_aliases_alias_replace_and_unalias() {
        let a = KeyAliases::default();
        assert_eq!(a.get('н'), None);
        let a = a.alias('н', target("y"));
        assert_eq!(a.get('н'), Some('y'));
        let a = a.alias('н', target("n"));
        assert_eq!(a.get('н'), Some('n'));
        let a = a.unalias('н');
        assert_eq!(a.get('н'), None);
        assert_eq!(a.clone().unalias('н'), a, "absent alias is a no-op");
    }

    #[test]
    fn rewrite_swaps_the_character_and_keeps_modifiers() {
        let a = KeyAliases::default().alias('ㅠ', target("b"));
        let key = |s: &str| parse_keys(s).unwrap()[0];
        assert_eq!(a.rewrite(key("ㅠ")), Some(key("b")));
        assert_eq!(a.rewrite(key("M-ㅠ")), Some(key("M-b")));
        assert_eq!(
            a.rewrite(key("C-ㅠ")),
            Some(key("C-b")),
            "ctrl form is normalized"
        );
        assert_eq!(a.rewrite(key("C-M-ㅠ")), Some(key("C-M-b")));
        assert_eq!(a.rewrite(key("x")), None, "no alias");
        assert_eq!(a.rewrite(key("RET")), None, "not a character key");
    }
}
