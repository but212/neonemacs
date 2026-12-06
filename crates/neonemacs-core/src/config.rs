//! Typed editor settings (docs/context.md §2.6, §4.4). Lua reads and writes them by name through
//! `get` and `set`, and every value is checked on the way in (I-11).

use crate::eol::Eol;
use crate::width::Metrics;
use alloc::borrow::ToOwned;
use alloc::format;
use alloc::string::String;
use core::num::NonZeroU8;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    fill_column: u16,
    metrics: Metrics,
    /// TAB inserts spaces up to the next tab stop instead of a tab character.
    expand_tabs: bool,
    case_fold_search: bool,
    syntax_highlight: bool,
    /// A failed repeated C-s or C-r restarts at the other end of the buffer.
    isearch_wrap: bool,
    /// A pending prefix key (`C-x-`, `ESC-`) replaces the echo-area message.
    echo_prefix: bool,
    max_file_size: u64,
    undo_limit: usize,
    kill_ring_max: usize,
    /// Typed characters that share one undo group.
    amalgamating_undo_limit: usize,
    /// Line ending of a new buffer, a missing file, and a file without any line break.
    default_eol: Eol,
    /// Program that runs `shell-command`, called as `program switch command`.
    shell: ShellSpec,
}

/// The shell that runs a `shell-command`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellSpec {
    program: String,
    switch: String,
}

impl ShellSpec {
    /// Creates a validated `ShellSpec`.
    ///
    /// # Errors
    /// Returns an error if `program` or `switch` is empty.
    pub fn new(program: impl Into<String>, switch: impl Into<String>) -> Result<Self, String> {
        let program = non_empty("shell-file-name", program.into())?;
        let switch = non_empty("shell-command-switch", switch.into())?;
        Ok(Self { program, switch })
    }

    #[must_use]
    pub fn program(&self) -> &str {
        &self.program
    }

    #[must_use]
    pub fn switch(&self) -> &str {
        &self.switch
    }
}

impl Default for ShellSpec {
    fn default() -> Self {
        let (program, switch) = if cfg!(windows) {
            ("cmd", "/C")
        } else {
            ("sh", "-c")
        };
        Self {
            program: program.to_owned(),
            switch: switch.to_owned(),
        }
    }
}

impl Config {
    /// Creates a `Config` with default settings.
    ///
    /// # Panics
    ///
    /// Panics only if internal default constants are invalid.
    #[must_use]
    pub fn new() -> Self {
        Self {
            fill_column: 70,
            metrics: Metrics::new(NonZeroU8::new(8).expect("8 is non-zero"), false),
            expand_tabs: false,
            case_fold_search: true,
            syntax_highlight: true,
            isearch_wrap: true,
            echo_prefix: true,
            max_file_size: 512 << 20,
            undo_limit: 4 << 20,
            kill_ring_max: 120,
            amalgamating_undo_limit: 20,
            default_eol: Eol::Lf,
            shell: ShellSpec::default(),
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        Self::new()
    }
}

/// A setting value crossing the Lua boundary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Value {
    Int(i64),
    Bool(bool),
    Str(String),
}

/// One configurable setting. Every name Lua can pass to `get` and `set` is a variant (I-52).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Setting {
    FillColumn,
    TabWidth,
    ExpandTabs,
    CaseFoldSearch,
    MaxFileSize,
    UndoLimit,
    KillRingMax,
    AmalgamatingUndoLimit,
    SyntaxHighlight,
    IsearchWrap,
    EchoPrefix,
    DefaultEol,
    ShellFileName,
    ShellCommandSwitch,
    AmbiguousWidth,
}

impl Setting {
    pub const ALL: &'static [Self] = &[
        Self::FillColumn,
        Self::TabWidth,
        Self::ExpandTabs,
        Self::CaseFoldSearch,
        Self::MaxFileSize,
        Self::UndoLimit,
        Self::KillRingMax,
        Self::AmalgamatingUndoLimit,
        Self::SyntaxHighlight,
        Self::IsearchWrap,
        Self::EchoPrefix,
        Self::DefaultEol,
        Self::ShellFileName,
        Self::ShellCommandSwitch,
        Self::AmbiguousWidth,
    ];

    /// Parses a setting name coming from Lua.
    ///
    /// # Errors
    /// Returns an error if `name` is not a recognized configuration setting.
    pub fn parse(name: &str) -> Result<Self, String> {
        Self::ALL
            .iter()
            .copied()
            .find(|s| s.name() == name)
            .ok_or_else(|| format!("unknown setting: {name}"))
    }

    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::FillColumn => "fill-column",
            Self::TabWidth => "tab-width",
            Self::ExpandTabs => "expand-tabs",
            Self::CaseFoldSearch => "case-fold-search",
            Self::MaxFileSize => "max-file-size",
            Self::UndoLimit => "undo-limit",
            Self::KillRingMax => "kill-ring-max",
            Self::AmalgamatingUndoLimit => "amalgamating-undo-limit",
            Self::SyntaxHighlight => "syntax-highlight",
            Self::IsearchWrap => "isearch-wrap",
            Self::EchoPrefix => "echo-prefix",
            Self::DefaultEol => "default-eol",
            Self::ShellFileName => "shell-file-name",
            Self::ShellCommandSwitch => "shell-command-switch",
            Self::AmbiguousWidth => "ambiguous-width",
        }
    }
}

impl Config {
    #[must_use]
    pub const fn fill_column(&self) -> u16 {
        self.fill_column
    }

    #[must_use]
    pub const fn expand_tabs(&self) -> bool {
        self.expand_tabs
    }

    #[must_use]
    pub const fn case_fold_search(&self) -> bool {
        self.case_fold_search
    }

    #[must_use]
    pub const fn syntax_highlight(&self) -> bool {
        self.syntax_highlight
    }

    #[must_use]
    pub const fn isearch_wrap(&self) -> bool {
        self.isearch_wrap
    }

    #[must_use]
    pub const fn echo_prefix(&self) -> bool {
        self.echo_prefix
    }

    #[must_use]
    pub const fn max_file_size(&self) -> u64 {
        self.max_file_size
    }

    #[must_use]
    pub const fn undo_limit(&self) -> usize {
        self.undo_limit
    }

    #[must_use]
    pub const fn kill_ring_max(&self) -> usize {
        self.kill_ring_max
    }

    #[must_use]
    pub const fn amalgamating_undo_limit(&self) -> usize {
        self.amalgamating_undo_limit
    }

    #[must_use]
    pub const fn default_eol(&self) -> Eol {
        self.default_eol
    }

    #[must_use]
    pub const fn shell_spec(&self) -> &ShellSpec {
        &self.shell
    }

    /// Tab stops and character widths for laying out text.
    #[must_use]
    pub const fn metrics(&self) -> Metrics {
        self.metrics
    }

    /// Returns the current value of `setting`.
    #[must_use]
    pub fn get(&self, setting: Setting) -> Value {
        match setting {
            Setting::FillColumn => Value::Int(i64::from(self.fill_column)),
            Setting::TabWidth => Value::Int(i64::from(self.metrics.tab.get())),
            Setting::ExpandTabs => Value::Bool(self.expand_tabs()),
            Setting::CaseFoldSearch => Value::Bool(self.case_fold_search()),
            Setting::SyntaxHighlight => Value::Bool(self.syntax_highlight()),
            Setting::IsearchWrap => Value::Bool(self.isearch_wrap()),
            Setting::EchoPrefix => Value::Bool(self.echo_prefix()),
            Setting::MaxFileSize => {
                Value::Int(i64::try_from(self.max_file_size).unwrap_or(i64::MAX))
            }
            Setting::UndoLimit => Value::Int(i64::try_from(self.undo_limit).unwrap_or(i64::MAX)),
            Setting::KillRingMax => {
                Value::Int(i64::try_from(self.kill_ring_max).unwrap_or(i64::MAX))
            }
            Setting::AmalgamatingUndoLimit => {
                Value::Int(i64::try_from(self.amalgamating_undo_limit).unwrap_or(i64::MAX))
            }
            Setting::DefaultEol => Value::Str(
                match self.default_eol {
                    Eol::Lf => "lf",
                    Eol::Crlf => "crlf",
                }
                .to_owned(),
            ),
            Setting::ShellFileName => Value::Str(self.shell.program.clone()),
            Setting::ShellCommandSwitch => Value::Str(self.shell.switch.clone()),
            Setting::AmbiguousWidth => Value::Int(if self.metrics.cjk { 2 } else { 1 }),
        }
    }

    /// Sets `setting` after checking the type and range. Errors leave the setting unchanged.
    ///
    /// # Errors
    /// Returns an error if `value` is out of bounds or has the wrong type.
    ///
    /// # Panics
    ///
    /// Panics only if internal range invariants are violated.
    pub fn set(&self, setting: Setting, value: Value) -> Result<Self, String> {
        let name = setting.name();
        let mut next = self.clone();
        match setting {
            Setting::ExpandTabs => next.expand_tabs = expect_bool(name, value)?,
            Setting::CaseFoldSearch => next.case_fold_search = expect_bool(name, value)?,
            Setting::SyntaxHighlight => next.syntax_highlight = expect_bool(name, value)?,
            Setting::IsearchWrap => next.isearch_wrap = expect_bool(name, value)?,
            Setting::EchoPrefix => next.echo_prefix = expect_bool(name, value)?,
            Setting::FillColumn => {
                next.fill_column =
                    bounded(name, expect_int(name, &value)?, 1, i64::from(u16::MAX))?;
            }
            Setting::TabWidth => {
                // Keep the historical cap where wider tabs can overflow usize display columns.
                let max = if usize::BITS >= 64 { u8::MAX } else { 16 };
                let width: u8 = bounded(name, expect_int(name, &value)?, 1, i64::from(max))?;
                next.metrics.tab = NonZeroU8::new(width).expect("validated tab width is non-zero");
            }
            Setting::MaxFileSize => {
                next.max_file_size = bounded(name, expect_int(name, &value)?, 1, i64::MAX)?;
            }
            Setting::UndoLimit => {
                next.undo_limit = bounded(name, expect_int(name, &value)?, 0, i64::MAX)?;
            }
            Setting::KillRingMax => {
                next.kill_ring_max = bounded(name, expect_int(name, &value)?, 1, i64::MAX)?;
            }
            Setting::AmalgamatingUndoLimit => {
                next.amalgamating_undo_limit =
                    bounded(name, expect_int(name, &value)?, 1, i64::MAX)?;
            }
            Setting::AmbiguousWidth => {
                next.metrics.cjk = bounded::<u8>(name, expect_int(name, &value)?, 1, 2)? == 2;
            }
            Setting::ShellFileName => {
                next.shell.program = non_empty(name, expect_str(name, value)?)?;
            }
            Setting::ShellCommandSwitch => {
                next.shell.switch = non_empty(name, expect_str(name, value)?)?;
            }
            Setting::DefaultEol => {
                let s = expect_str(name, value)?;
                next.default_eol = match s.as_str() {
                    "lf" => Eol::Lf,
                    "crlf" => Eol::Crlf,
                    _ => return Err(format!("{name} must be \"lf\" or \"crlf\"")),
                };
            }
        }
        Ok(next)
    }
}

fn expect_bool(name: &str, value: Value) -> Result<bool, String> {
    match value {
        Value::Bool(on) => Ok(on),
        _ => Err(format!("{name} takes a boolean")),
    }
}

fn expect_int(name: &str, value: &Value) -> Result<i64, String> {
    match value {
        Value::Int(n) => Ok(*n),
        _ => Err(format!("{name} takes an integer")),
    }
}

fn expect_str(name: &str, value: Value) -> Result<String, String> {
    match value {
        Value::Str(s) => Ok(s),
        _ => Err(format!("{name} takes a string")),
    }
}

fn non_empty(name: &str, s: String) -> Result<String, String> {
    if s.is_empty() {
        return Err(format!("{name} must not be empty"));
    }
    Ok(s)
}

fn bounded<T: TryFrom<i64>>(name: &str, n: i64, min: i64, max: i64) -> Result<T, String> {
    if !(min..=max).contains(&n) {
        return Err(format!("{name} must be between {min} and {max}"));
    }
    T::try_from(n).map_err(|_| format!("{name} is out of range"))
}

#[cfg(test)]
mod tests {
    use alloc::vec::Vec;

    use super::*;

    #[test]
    fn get_and_set_validate_values_and_update_config() {
        let c = Config::default();
        assert_eq!(c.get(Setting::FillColumn), Value::Int(70));
        assert_eq!(c.get(Setting::CaseFoldSearch), Value::Bool(true));
        let c = c.set(Setting::FillColumn, Value::Int(33)).unwrap();
        assert_eq!(c.fill_column(), 33);
        assert!(c.set(Setting::TabWidth, Value::Int(0)).is_err());
        assert!(c.set(Setting::FillColumn, Value::Bool(true)).is_err());
        assert_eq!(c.get(Setting::TabWidth), Value::Int(8));

        assert_eq!(c.get(Setting::DefaultEol), Value::Str("lf".to_owned()));
        let c = c
            .set(Setting::DefaultEol, Value::Str("crlf".to_owned()))
            .unwrap();
        assert_eq!(c.default_eol(), Eol::Crlf);
        assert!(
            c.set(Setting::DefaultEol, Value::Str("cr".to_owned()))
                .is_err()
        );
        assert_eq!(
            c.set(Setting::DefaultEol, Value::Int(1)),
            Err("default-eol takes a string".to_owned())
        );

        assert_eq!(c.shell_spec(), &ShellSpec::default());
        let c = c
            .set(Setting::ShellFileName, Value::Str("pwsh".to_owned()))
            .unwrap()
            .set(
                Setting::ShellCommandSwitch,
                Value::Str("-Command".to_owned()),
            )
            .unwrap();
        assert_eq!(c.shell_spec(), &ShellSpec::new("pwsh", "-Command").unwrap());
        assert_eq!(c.shell_spec().program(), "pwsh");
        assert_eq!(c.shell_spec().switch(), "-Command");
        assert!(ShellSpec::new("", "-c").is_err());
        assert!(ShellSpec::new("sh", "").is_err());
        assert_eq!(
            c.set(Setting::ShellFileName, Value::Str(String::new())),
            Err("shell-file-name must not be empty".to_owned())
        );
        assert_eq!(
            c.set(Setting::ShellCommandSwitch, Value::Bool(true)),
            Err("shell-command-switch takes a string".to_owned())
        );

        assert_eq!(c.get(Setting::AmbiguousWidth), Value::Int(1));
        assert!(!c.metrics().cjk);
        let c = c.set(Setting::AmbiguousWidth, Value::Int(2)).unwrap();
        assert!(c.metrics().cjk);
        assert_eq!(c.metrics().tab.get(), 8);
        assert_eq!(
            c.set(Setting::AmbiguousWidth, Value::Int(3)),
            Err("ambiguous-width must be between 1 and 2".to_owned())
        );

        assert_eq!(c.get(Setting::ExpandTabs), Value::Bool(false));
        let c = c.set(Setting::ExpandTabs, Value::Bool(true)).unwrap();
        assert!(c.expand_tabs());
        assert_eq!(
            c.set(Setting::ExpandTabs, Value::Int(1)),
            Err("expand-tabs takes a boolean".to_owned())
        );
        for (setting, n) in [
            (Setting::FillColumn, 0),
            (Setting::MaxFileSize, 0),
            (Setting::KillRingMax, 0),
            (Setting::AmalgamatingUndoLimit, 0),
        ] {
            assert!(c.set(setting, Value::Int(n)).is_err());
        }
    }

    #[test]
    fn tab_width_respects_the_target_column_range() {
        let c = Config::default();
        let max = if usize::BITS >= 64 { 255 } else { 16 };
        let wide = c.set(Setting::TabWidth, Value::Int(max)).unwrap();
        assert_eq!(wide.get(Setting::TabWidth), Value::Int(max));
        assert!(c.set(Setting::TabWidth, Value::Int(max + 1)).is_err());
    }

    #[test]
    fn every_setting_round_trips_and_parses_by_name() {
        let c = Config::default();
        for &s in Setting::ALL {
            assert_eq!(Setting::parse(s.name()), Ok(s));
            assert_eq!(c.set(s, c.get(s)), Ok(c.clone()));
        }
        assert_eq!(
            Setting::parse("nope"),
            Err("unknown setting: nope".to_owned())
        );
    }

    #[test]
    fn boolean_settings_update_only_the_selected_option() {
        type Getter = fn(&Config) -> bool;
        let options: [(Setting, Getter, bool); 5] = [
            (Setting::ExpandTabs, Config::expand_tabs, false),
            (Setting::CaseFoldSearch, Config::case_fold_search, true),
            (Setting::SyntaxHighlight, Config::syntax_highlight, true),
            (Setting::IsearchWrap, Config::isearch_wrap, true),
            (Setting::EchoPrefix, Config::echo_prefix, true),
        ];
        let config = Config::default();
        for &setting in Setting::ALL {
            assert_eq!(
                matches!(config.get(setting), Value::Bool(_)),
                options.iter().any(|&(option, _, _)| option == setting)
            );
        }
        for (setting, getter, default) in options {
            assert_eq!(getter(&config), default);
            assert_eq!(config.get(setting), Value::Bool(default));
            let changed = config.set(setting, Value::Bool(!default)).unwrap();
            assert_eq!(getter(&changed), !default);
            assert_eq!(changed.get(setting), Value::Bool(!default));
            for &other in Setting::ALL.iter().filter(|&&other| other != setting) {
                assert_eq!(changed.get(other), config.get(other));
            }
        }
    }

    #[test]
    fn tab_width_and_ambiguous_width_can_change_independently() {
        let config = Config::default()
            .set(Setting::TabWidth, Value::Int(4))
            .unwrap()
            .set(Setting::AmbiguousWidth, Value::Int(2))
            .unwrap();
        assert_eq!(config.metrics().tab.get(), 4);
        assert!(config.metrics().cjk);

        let config = config.set(Setting::TabWidth, Value::Int(6)).unwrap();
        assert_eq!(config.metrics().tab.get(), 6);
        assert_eq!(config.get(Setting::AmbiguousWidth), Value::Int(2));

        let config = config.set(Setting::AmbiguousWidth, Value::Int(1)).unwrap();
        assert_eq!(config.get(Setting::TabWidth), Value::Int(6));
        assert!(!config.metrics().cjk);
    }

    #[test]
    fn all_lists_every_variant_once() {
        // The match has no wildcard, so a new variant fails to compile until it gets an index;
        // the length check then fails until the variant is added to `ALL`.
        const fn index(s: Setting) -> usize {
            match s {
                Setting::FillColumn => 0,
                Setting::TabWidth => 1,
                Setting::ExpandTabs => 2,
                Setting::CaseFoldSearch => 3,
                Setting::MaxFileSize => 4,
                Setting::UndoLimit => 5,
                Setting::KillRingMax => 6,
                Setting::AmalgamatingUndoLimit => 7,
                Setting::SyntaxHighlight => 8,
                Setting::IsearchWrap => 9,
                Setting::EchoPrefix => 10,
                Setting::DefaultEol => 11,
                Setting::ShellFileName => 12,
                Setting::ShellCommandSwitch => 13,
                Setting::AmbiguousWidth => 14,
            }
        }
        let indexes: Vec<usize> = Setting::ALL.iter().map(|&s| index(s)).collect();
        assert_eq!(indexes, (0..15).collect::<Vec<usize>>());
    }
}
