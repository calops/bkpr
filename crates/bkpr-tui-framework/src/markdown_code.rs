//! Worker-side syntax scopes and language labels; colors stay in the shared theme.
use crate::Role;
use devicons::{File, icon_for_file};
use std::{ops::Range, sync::LazyLock};
use syntect::parsing::{ParseState, Scope, ScopeStack, SyntaxSet};

static SYNTAXES: LazyLock<SyntaxSet> = LazyLock::new(SyntaxSet::load_defaults_nonewlines);

/// A code token's semantic ink, resolved against the attached terminal's theme.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Token {
    /// A language keyword or storage modifier.
    Keyword,
    /// A string or character literal.
    String,
    /// A numeric literal.
    Number,
    /// A source comment.
    Comment,
    /// A type name.
    Type,
    /// A function name.
    Function,
    /// A language operator.
    Operator,
}

impl Token {
    pub(super) fn role(self) -> Role {
        match self {
            Self::Keyword => Role::Accent,
            Self::String => Role::Success,
            Self::Number => Role::Warning,
            Self::Comment => Role::Muted,
            Self::Type => Role::Info,
            Self::Function => Role::BrightInfo,
            Self::Operator => Role::Secondary,
        }
    }
}

static SCOPES: LazyLock<[(Scope, Token); 11]> = LazyLock::new(|| {
    [
        ("comment", Token::Comment),
        ("string", Token::String),
        ("constant.numeric", Token::Number),
        ("constant.language", Token::Keyword),
        ("keyword.operator", Token::Operator),
        ("keyword", Token::Keyword),
        ("storage", Token::Keyword),
        ("entity.name.function", Token::Function),
        ("support.function", Token::Function),
        ("entity.name.type", Token::Type),
        ("support.type", Token::Type),
    ]
    .map(|(scope, token)| (Scope::new(scope).expect("static syntax scope"), token))
});

pub(super) struct Highlighter {
    parser: ParseState,
    scopes: ScopeStack,
}

pub(super) fn prepare(language: &str, highlight: bool) -> (String, Option<Highlighter>) {
    let syntax = (highlight && !language.is_empty())
        .then(|| SYNTAXES.find_syntax_by_token(language))
        .flatten();
    let name = syntax.map_or(
        if language.is_empty() {
            "Code"
        } else {
            language
        },
        |syntax| syntax.name.as_str(),
    );
    let extension = syntax
        .and_then(|syntax| syntax.file_extensions.first())
        .map(String::as_str);
    let icon = extension.map_or('\u{f121}', |extension| {
        // A trailing-slash sentinel keeps catalog misses from inspecting the filesystem.
        let mut file = File::new("/");
        file.name = extension;
        icon_for_file(file, &None).icon
    });
    let highlighter = syntax.map(|syntax| Highlighter {
        parser: ParseState::new(syntax),
        scopes: ScopeStack::new(),
    });
    (format!("{icon} {name}"), highlighter)
}

impl Highlighter {
    pub(super) fn line(
        &mut self,
        text: &str,
        mut emit: impl FnMut(Range<usize>, Option<Token>),
    ) -> bool {
        let Ok(operations) = self.parser.parse_line(text, &SYNTAXES) else {
            emit(0..text.len(), None);
            return false;
        };
        let token = |scopes: &ScopeStack| {
            scopes.as_slice().iter().rev().find_map(|&scope| {
                SCOPES
                    .iter()
                    .find_map(|&(prefix, token)| prefix.is_prefix_of(scope).then_some(token))
            })
        };
        let mut start = 0;
        for (at, operation) in operations {
            if at > start {
                emit(start..at, token(&self.scopes));
            }
            self.scopes
                .apply(&operation)
                .expect("syntect emits balanced scopes");
            start = at;
        }
        if start < text.len() {
            emit(start..text.len(), token(&self.scopes));
        }
        true
    }
}
