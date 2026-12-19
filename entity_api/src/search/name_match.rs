//! Prefix matching for people and organizations: full-text search stems
//! proper names, so their searchers test `LOWER(field) LIKE LOWER('term%')`.
//! The database lowercases both sides, as its `LOWER` and Rust's
//! `to_lowercase` disagree outside ASCII.

use sea_orm::sea_query::{BinOper, Condition, Expr, Func, IntoCondition, SimpleExpr};
use sea_orm::ExprTrait;

/// Scores by match quality, normally above content's `ts_rank`; text
/// repeating every word of a multi-word query can pass the prefix tiers.
pub(crate) const EXACT: f32 = 1.0;
pub(crate) const WHOLE_PREFIX: f32 = 0.95;
pub(crate) const NAME_PREFIX: f32 = 0.9;
pub(crate) const OTHER_PREFIX: f32 = 0.85;

/// LIKE's escape character: not a backslash, whose quoting differs by backend.
const ESCAPE: char = '!';

/// Characters that start a new word besides a space, so `jones` finds
/// Smith-Jones and `brien` finds O'Brien. Not `.` or `@`, and in an email only
/// before the `@`: its domain would then match (`co` finding every `.com`).
const WORD_BREAKS: [char; 3] = ['-', '\'', '\u{2019}'];

/// The query compiled for prefix matching. Of the full-text syntax, `or`
/// between words separates alternatives, `-word` is ignored (a prefix would
/// exclude too many names) and quotes are dropped. Inside quotes both are words.
pub(crate) struct NameQuery {
    alternatives: Vec<Alternative>,
}

/// One side of an `or`. Case is left as typed, for the database to fold.
struct Alternative {
    /// The words as typed, joined by single spaces.
    whole: String,
    /// The words, split at [`WORD_BREAKS`] as well as at whitespace.
    terms: Vec<String>,
}

impl Alternative {
    fn new<'a>(tokens: impl Iterator<Item = &'a str>) -> Self {
        let tokens: Vec<&str> = tokens
            .map(|t| t.trim_matches('"'))
            .filter(|t| !t.is_empty())
            .collect();
        Self {
            whole: tokens.join(" "),
            terms: tokens
                .iter()
                .flat_map(|t| t.split(WORD_BREAKS))
                .filter(|t| !t.is_empty())
                .map(str::to_string)
                .collect(),
        }
    }
}

impl NameQuery {
    pub(crate) fn new(raw: &str) -> Self {
        // Each token with whether a quote was open before it: an odd number
        // of quotes in a token opens or closes one.
        let tokens: Vec<(bool, &str)> = raw
            .split_whitespace()
            .scan(false, |open, t| {
                let quoted = *open;
                *open ^= t.matches('"').count() % 2 == 1;
                Some((quoted, t))
            })
            .filter(|(quoted, t)| *quoted || !(t.len() > 1 && t.starts_with('-')))
            .collect();
        // A leading or trailing `or` is a word, so a person named Or is found.
        let inner = 1..tokens.len().saturating_sub(1);
        let positioned: Vec<(usize, (bool, &str))> = tokens.into_iter().enumerate().collect();
        let alternatives = positioned
            .split(|(at, (quoted, t))| {
                inner.contains(at) && !quoted && t.eq_ignore_ascii_case("or")
            })
            .map(|side| Alternative::new(side.iter().map(|(_, (_, t))| *t)))
            .filter(|alternative| !alternative.terms.is_empty())
            .collect();
        Self { alternatives }
    }

    /// No terms survived (only quotes or `-words`): searchers return no rows
    /// rather than a condition that matches everyone.
    pub(crate) fn is_empty(&self) -> bool {
        self.alternatives.is_empty()
    }

    /// Some field equals an alternative, ignoring case.
    pub(crate) fn equals_any(&self, fields: &[&'static str]) -> Condition {
        self.some_alternative(|alternative| {
            any(fields, |field| {
                lower(field)
                    .eq(Func::lower(Expr::val(alternative.whole.clone())))
                    .into_condition()
            })
        })
    }

    /// Some field starts with an alternative.
    pub(crate) fn whole_prefix_of_any(&self, fields: &[&'static str]) -> Condition {
        self.some_alternative(|alternative| {
            any(fields, |field| {
                starts_with(lower(field), "", &alternative.whole, "").into_condition()
            })
        })
    }

    /// Every term of an alternative starts a word of some field: `jane do`
    /// finds Jane Doe, `corp` Acme Corporation, and `jones` Smith-Jones. A
    /// term may instead start a word of `email` before its `@`.
    pub(crate) fn every_term_starts_a_word(
        &self,
        fields: &[&'static str],
        email: Option<&'static str>,
    ) -> Condition {
        self.some_alternative(|alternative| {
            alternative
                .terms
                .iter()
                .fold(Condition::all(), |all, term| {
                    let named = any(fields, |field| {
                        Condition::any()
                            .add(starts_with(words(field), "", term, ""))
                            .add(starts_with(words(field), "% ", term, ""))
                    });
                    all.add(match email {
                        Some(email) => named.add(starts_a_local_word(email, term)),
                        None => named,
                    })
                })
        })
    }

    /// `test` holds for at least one alternative.
    fn some_alternative(&self, test: impl Fn(&Alternative) -> Condition) -> Condition {
        self.alternatives
            .iter()
            .fold(Condition::any(), |some, alternative| {
                some.add(test(alternative))
            })
    }
}

/// `LOWER(<field>)`, where `field` is a SQL expression such as `"users"."email"`.
fn lower(field: &'static str) -> Expr {
    Func::lower(Expr::cust(field)).into()
}

/// `LOWER(<field>)` with every [`WORD_BREAKS`] character replaced by a space,
/// so a word starts only at the beginning or after a space. Nested `REPLACE`,
/// which both backends have (`translate` is Postgres only).
fn words(field: &'static str) -> SimpleExpr {
    WORD_BREAKS.iter().fold(lower(field), |text, word_break| {
        Func::cust("REPLACE")
            .arg(text)
            .arg(word_break.to_string())
            .arg(" ")
            .into()
    })
}

/// `term` starts `email` or follows a [`WORD_BREAKS`] character before its
/// `@`: `patrick` finds `sean-patrick@acme-corp.com`, `corp` does not.
fn starts_a_local_word(email: &'static str, term: &str) -> Condition {
    WORD_BREAKS.iter().fold(
        Condition::any().add(starts_with(lower(email), "", term, "")),
        |some, word_break| {
            some.add(starts_with(
                lower(email),
                &format!("%{word_break}"),
                term,
                "@%",
            ))
        },
    )
}

/// `<text> LIKE LOWER('<lead><term>%<tail>')`, with the term's own wildcards
/// escaped so `50%` or `a_b` match literally.
fn starts_with(text: SimpleExpr, lead: &str, term: &str, tail: &str) -> SimpleExpr {
    let escaped: String = term
        .chars()
        .flat_map(|c| match c {
            '%' | '_' | ESCAPE => vec![ESCAPE, c],
            c => vec![c],
        })
        .collect();
    // Built from operators rather than a SQL template: a template's
    // placeholders (`$1` or `?`) differ by backend.
    let pattern = Expr::expr(Func::lower(Expr::val(format!("{lead}{escaped}%{tail}"))))
        .binary(BinOper::Escape, Expr::cust(format!("'{ESCAPE}'")));
    text.binary(BinOper::Like, pattern)
}

/// `test` holds for at least one of `fields`.
fn any(fields: &[&'static str], test: impl Fn(&'static str) -> Condition) -> Condition {
    fields
        .iter()
        .fold(Condition::any(), |any, field| any.add(test(field)))
}

#[cfg(test)]
#[path = "name_match_tests.rs"]
mod tests;
