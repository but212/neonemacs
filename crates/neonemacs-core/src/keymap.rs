//! Keys, their normalization from the terminal (I-09), the key-string parser,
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

/// A non-empty sequence of keys (free semigroup/monoid element over `Key`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct KeySeq(Vec<Key>);

impl KeySeq {
    #[must_use]
    pub fn single(key: Key) -> Self {
        Self(alloc::vec![key])
    }

    #[must_use]
    pub fn from_keys(keys: Vec<Key>) -> Option<Self> {
        if keys.is_empty() {
            None
        } else {
            Some(Self(keys))
        }
    }

    #[must_use]
    pub fn keys(&self) -> &[Key] {
        &self.0
    }

    #[must_use]
    pub fn describe(&self) -> String {
        let mut out = String::new();
        for (i, key) in self.0.iter().enumerate() {
            if i > 0 {
                out.push(' ');
            }
            out.push_str(&key.describe());
        }
        out
    }
}

/// Key prefix waiting for its next key.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Prefix(PrefixRepr);

#[derive(Debug, Clone, Default, PartialEq, Eq)]
enum PrefixRepr {
    #[default]
    None,
    Meta,
    Keys(KeySeq),
}

impl Prefix {
    #[must_use]
    pub const fn none() -> Self {
        Self(PrefixRepr::None)
    }

    #[must_use]
    pub const fn is_empty(&self) -> bool {
        matches!(self.0, PrefixRepr::None)
    }

    #[must_use]
    pub const fn from_seq(keys: KeySeq) -> Self {
        Self(PrefixRepr::Keys(keys))
    }

    #[must_use]
    pub fn with_keys(keys: Vec<Key>) -> Self {
        KeySeq::from_keys(keys).map_or(Self(PrefixRepr::None), Self::from_seq)
    }

    #[must_use]
    pub const fn with_meta() -> Self {
        Self(PrefixRepr::Meta)
    }

    #[must_use]
    pub fn describe(&self) -> String {
        match &self.0 {
            PrefixRepr::None => String::new(),
            PrefixRepr::Meta => "ESC-".to_owned(),
            PrefixRepr::Keys(keys) => {
                let mut out = keys.describe();
                out.push('-');
                out
            }
        }
    }

    /// Forms a lookup key without interpreting a rewritten alias as a fresh key event.
    pub(crate) fn sequence(&self, key: Key) -> KeySeq {
        match &self.0 {
            PrefixRepr::None => KeySeq::single(key),
            PrefixRepr::Meta => KeySeq::single(key.with_meta()),
            PrefixRepr::Keys(keys) => {
                let mut next = Vec::with_capacity(keys.keys().len() + 1);
                next.extend_from_slice(keys.keys());
                next.push(key);
                KeySeq(next)
            }
        }
    }
}

/// Parses any non-empty whitespace-separated key sequence.
///
/// # Errors
/// Returns an error message if `s` is empty or contains unrecognized keys.
pub fn parse_key_seq(s: &str) -> Result<KeySeq, String> {
    let mut out = Vec::new();
    for tok in s.split_whitespace() {
        out.push(parse_key(tok)?);
    }
    KeySeq::from_keys(out).ok_or_else(|| "empty key sequence".to_owned())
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

/// One ASCII graphic character (`!`..=`~`): what a key alias stands for (I-29).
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

/// Characters typed in another layout that stand for an ASCII key. Empty by default (I-29).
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
    pub fn bind(mut self, keys: KeySeq, name: &str) -> Self {
        self.bindings.insert(keys, name.to_owned());
        self
    }

    /// Binds `keys` parsed from string notation to command `name`.
    ///
    /// # Errors
    /// Returns an error message if the notation cannot be parsed.
    pub fn bind_str(self, keys: &str, name: &str) -> Result<Self, String> {
        Ok(self.bind(parse_key_seq(keys)?, name))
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

    #[must_use]
    pub fn has_prefix(&self, prefix: &[Key]) -> bool {
        !prefix.is_empty()
            && self
                .bindings
                .keys()
                .any(|seq| seq.keys().len() > prefix.len() && seq.keys().starts_with(prefix))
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

    use super::*;

    #[test]
    fn parses_sequences_and_rejects_garbage() {
        assert_eq!(
            parse_key("C-x").unwrap(),
            Key {
                code: Code::Char('x'),
                ctrl: true,
                meta: false
            }
        );
        assert_eq!(
            parse_key("C-f").unwrap(),
            Key {
                code: Code::Char('f'),
                ctrl: true,
                meta: false
            }
        );
        assert!(parse_key("C-left").is_err());
        assert!(parse_key("nope").is_err());
        assert!(parse_key_seq("").is_err());
        assert_eq!(
            parse_key_seq("a b").unwrap(),
            KeySeq::from_keys(alloc::vec![
                Key::plain(Code::Char('a')),
                Key::plain(Code::Char('b'))
            ])
            .unwrap()
        );
        assert_eq!(
            parse_key_seq("C-c a b").unwrap(),
            KeySeq::from_keys(alloc::vec![
                Key::ctrl('c'),
                Key::plain(Code::Char('a')),
                Key::plain(Code::Char('b'))
            ])
            .unwrap()
        );
        assert!(parse_key_seq("C-x C-f C-s").is_ok());
    }

    #[test]
    fn previously_reserved_keys_can_be_bound() {
        for notation in ["C-g", "ESC", "C-x", "C-x C-g", "C-c a b"] {
            let seq = parse_key_seq(notation).unwrap();
            let map = Keymap::default().bind_str(notation, "undo").unwrap();
            assert_eq!(map.lookup(&seq), Some("undo"), "{notation}");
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
        let a = a.alias('н', AliasTarget::parse("y").unwrap());
        assert_eq!(a.get('н'), Some('y'));
        let a = a.alias('н', AliasTarget::parse("n").unwrap());
        assert_eq!(a.get('н'), Some('n'));
        let a = a.unalias('н');
        assert_eq!(a.get('н'), None);
        assert_eq!(a.clone().unalias('н'), a, "absent alias is a no-op");
    }

    #[test]
    fn rewrite_swaps_the_character_and_keeps_modifiers() {
        let a = KeyAliases::default().alias('ㅠ', AliasTarget::parse("b").unwrap());
        let key = |s: &str| parse_key(s).unwrap();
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
