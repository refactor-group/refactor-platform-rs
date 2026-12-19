use sea_orm::sea_query::{PostgresQueryBuilder, Query};

use super::*;

/// The condition as Postgres SQL with values inlined, for shape assertions.
fn sql(condition: Condition) -> String {
    Query::select()
        .expr(Expr::val(1))
        .cond_where(condition)
        .to_string(PostgresQueryBuilder)
}

/// Each alternative's whole text and terms.
fn parsed(raw: &str) -> Vec<(String, Vec<String>)> {
    NameQuery::new(raw)
        .alternatives
        .into_iter()
        .map(|alternative| (alternative.whole, alternative.terms))
        .collect()
}

fn alternative(whole: &str, terms: &[&str]) -> (String, Vec<String>) {
    (
        whole.to_string(),
        terms.iter().map(|t| t.to_string()).collect(),
    )
}

#[test]
fn terms_are_stripped_of_quotes_and_keep_their_case() {
    assert_eq!(
        parsed("  \"Jane\"   DOE "),
        [alternative("Jane DOE", &["Jane", "DOE"])]
    );
}

#[test]
fn or_between_words_separates_alternatives() {
    assert_eq!(
        parsed("jane doe OR bob or or \""),
        [
            alternative("jane doe", &["jane", "doe"]),
            alternative("bob", &["bob"]),
        ]
    );
    // At either end, and in quotes, it is a word like any other.
    assert_eq!(parsed("or"), [alternative("or", &["or"])]);
    assert_eq!(parsed("or jane"), [alternative("or jane", &["or", "jane"])]);
    assert_eq!(parsed("jane or"), [alternative("jane or", &["jane", "or"])]);
    assert_eq!(
        parsed("jane \"or\" bob"),
        [alternative("jane or bob", &["jane", "or", "bob"])]
    );
}

#[test]
fn or_and_an_exclusion_inside_quotes_are_words() {
    assert_eq!(
        parsed("\"jane or bob\""),
        [alternative("jane or bob", &["jane", "or", "bob"])]
    );
    // A quote left open quotes the rest of the query.
    assert_eq!(
        parsed("\"jane or bob"),
        [alternative("jane or bob", &["jane", "or", "bob"])]
    );
    // Outside the quotes `or` still separates.
    assert_eq!(
        parsed("\"jane or doe\" or bob"),
        [
            alternative("jane or doe", &["jane", "or", "doe"]),
            alternative("bob", &["bob"]),
        ]
    );
    assert_eq!(
        parsed("\"jane -doe\" -bob"),
        [alternative("jane -doe", &["jane", "doe"])]
    );
}

#[test]
fn excluded_words_are_ignored() {
    assert_eq!(parsed("jane -doe"), [alternative("jane", &["jane"])]);
    assert!(NameQuery::new("-doe").is_empty());
    // An exclusion next to `or` leaves it at the end, where it is a word.
    assert_eq!(
        parsed("jane or -doe"),
        [alternative("jane or", &["jane", "or"])]
    );
}

#[test]
fn any_alternative_may_match() {
    let rendered = sql(NameQuery::new("jane or bob").equals_any(&["f"]));
    assert!(
        rendered.contains("LOWER(f) = LOWER('jane') OR LOWER(f) = LOWER('bob')"),
        "{rendered}"
    );
}

#[test]
fn the_database_lowercases_both_sides() {
    let q = NameQuery::new("\u{c9}lodie");
    let exact = sql(q.equals_any(&["f"]));
    assert!(exact.contains("LOWER(f) = LOWER('\u{c9}lodie')"), "{exact}");
    let prefix = sql(q.whole_prefix_of_any(&["f"]));
    assert!(
        prefix.contains("LOWER(f) LIKE LOWER('\u{c9}lodie%') ESCAPE ('!')"),
        "{prefix}"
    );
}

#[test]
fn a_query_of_only_quotes_has_no_terms() {
    assert!(NameQuery::new(r#"" """#).is_empty());
}

#[test]
fn like_wildcards_in_a_term_are_escaped() {
    let rendered = sql(NameQuery::new("50%_off!").whole_prefix_of_any(&["f"]));
    assert!(
        rendered.contains("LIKE LOWER('50!%!_off!!%') ESCAPE ('!')"),
        "{rendered}"
    );
}

#[test]
fn hyphens_and_apostrophes_split_terms_but_not_the_whole_query() {
    assert_eq!(
        parsed("Smith-Jones O'Brien d\u{2019}Arcy -"),
        [alternative(
            "Smith-Jones O'Brien d\u{2019}Arcy -",
            &["Smith", "Jones", "O", "Brien", "d", "Arcy"]
        )]
    );
    // An email's dots and `@` are not word breaks.
    assert_eq!(
        parsed("jane.doe@acme.com"),
        [alternative("jane.doe@acme.com", &["jane.doe@acme.com"])]
    );
}

#[test]
fn every_term_must_start_a_word_of_some_field() {
    let rendered = sql(NameQuery::new("jane do").every_term_starts_a_word(&["a", "b"], None));
    for term in ["jane", "do"] {
        for field in ["a", "b"] {
            // The field with each word break replaced by a space.
            let words = format!(
                "REPLACE(REPLACE(REPLACE(LOWER({field}), '-', ' '), E'\\'', ' '), '\u{2019}', ' ')"
            );
            for pattern in [format!("'{term}%'"), format!("'% {term}%'")] {
                let test = format!("{words} LIKE LOWER({pattern}) ESCAPE ('!')");
                assert!(rendered.contains(&test), "{test} in {rendered}");
            }
        }
    }
    // Terms are AND-ed; fields within a term are OR-ed.
    assert!(rendered.contains(") AND ("), "{rendered}");
}

#[test]
fn a_term_starts_a_word_of_an_email_only_before_its_at_sign() {
    let rendered = sql(NameQuery::new("corp").every_term_starts_a_word(&["a"], Some("e")));
    for pattern in [
        "'corp%'",
        "'%-corp%@%'",
        "E'%\\'corp%@%'",
        "'%\u{2019}corp%@%'",
    ] {
        let test = format!("LOWER(e) LIKE LOWER({pattern}) ESCAPE ('!')");
        assert!(rendered.contains(&test), "{test} in {rendered}");
    }
    // The email's word breaks are never replaced, which would reach its domain.
    assert!(!rendered.contains("REPLACE(LOWER(e)"), "{rendered}");
}
