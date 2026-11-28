//! The highlighting tokenizer: total over any text, and in agreement with the parser on every
//! atom and rest of text it accepts.

mod common;
use common::*;
use proptest::prelude::*;
use reuben_pattern::{parse, tokens, Class, Expr, ExprKind, Token};

/// `src` as (class, text) pairs.
fn classed(src: &str) -> Vec<(Class, &str)> {
    tokens(src).map(|t| (t.class, &src[t.span])).collect()
}

fn assert_total(src: &str) {
    let mut at = 0;
    for Token { span, .. } in tokens(src) {
        assert_eq!(span.start, at, "{src:?}: a gap or overlap at {at}");
        assert!(span.end > span.start, "{src:?}: an empty token at {at}");
        assert!(
            src.is_char_boundary(span.start) && src.is_char_boundary(span.end),
            "{src:?}: {span:?} splits a char"
        );
        at = span.end;
    }
    assert_eq!(at, src.len(), "{src:?}: the tokens stop short");
}

/// Every number, note and rest leaf of `expr`.
fn leaves<'a>(expr: &'a Expr, out: &mut Vec<&'a Expr>) {
    match &expr.kind {
        ExprKind::Number(_) | ExprKind::Note(_) | ExprKind::Rest => out.push(expr),
        ExprKind::Seq(steps) | ExprKind::Alt(steps) => {
            steps.iter().for_each(|s| leaves(&s.expr, out));
        }
        ExprKind::Stack(exprs) | ExprKind::Choice(exprs) => {
            exprs.iter().for_each(|e| leaves(e, out));
        }
        ExprKind::Poly { layers, .. } => {
            layers.iter().flatten().for_each(|s| leaves(&s.expr, out));
        }
        ExprKind::Fast(e, _) | ExprKind::Slow(e, _) | ExprKind::Degrade(e, _) => leaves(e, out),
        ExprKind::Euclid { expr, .. } => leaves(expr, out),
    }
}

fn leaf_class(kind: &ExprKind) -> Class {
    match kind {
        ExprKind::Rest => Class::Rest,
        _ => Class::Atom,
    }
}

/// Each leaf of what `parse` makes of `src` is one token of its class. A `..` range's steps and a
/// step lengthened by `_` carry a span over more than their own text; only their first token is
/// theirs.
fn assert_agrees(src: &str) {
    let Ok(ast) = parse(src) else { return };
    // An empty body parses to a rest spanning the whole (blank) text, which is no rest token.
    if src.trim().is_empty() {
        return;
    }
    let toks: Vec<Token> = tokens(src).collect();
    let mut found = Vec::new();
    leaves(&ast.root, &mut found);
    for leaf in found {
        let token = toks
            .iter()
            .find(|t| t.span.start == leaf.span.start)
            .unwrap_or_else(|| panic!("{src:?}: no token starts the leaf at {:?}", leaf.span));
        assert_eq!(
            token.class,
            leaf_class(&leaf.kind),
            "{src:?}: {:?} at {:?}",
            &src[token.span.clone()],
            leaf.span
        );
        let stretched = src[leaf.span.clone()].contains(char::is_whitespace);
        if !stretched {
            assert_eq!(token.span, leaf.span, "{src:?}");
        }
    }
}

#[test]
fn each_construct_has_its_class() {
    use Class::*;
    assert_eq!(
        classed("0 -1.5 4%3 c4 eb3 f#2 c-1"),
        [
            (Atom, "0"),
            (Whitespace, " "),
            (Atom, "-1.5"),
            (Whitespace, " "),
            (Atom, "4%3"),
            (Whitespace, " "),
            (Atom, "c4"),
            (Whitespace, " "),
            (Atom, "eb3"),
            (Whitespace, " "),
            (Atom, "f#2"),
            (Whitespace, " "),
            (Atom, "c-1"),
        ]
    );
    assert_eq!(
        classed("~ - _"),
        [
            (Rest, "~"),
            (Whitespace, " "),
            (Rest, "-"),
            (Whitespace, " "),
            (Rest, "_"),
        ]
    );
    assert_eq!(
        classed("[a, b]|<c>{d}.0..3"),
        [
            (Structure, "["),
            (Atom, "a"),
            (Structure, ","),
            (Whitespace, " "),
            (Atom, "b"),
            (Structure, "]"),
            (Structure, "|"),
            (Structure, "<"),
            (Atom, "c"),
            (Structure, ">"),
            (Structure, "{"),
            (Atom, "d"),
            (Structure, "}"),
            (Structure, "."),
            (Atom, "0"),
            (Structure, ".."),
            (Atom, "3"),
        ]
    );
}

#[test]
fn a_modifier_takes_the_number_written_after_it() {
    use Class::*;
    assert_eq!(
        classed("0*2 1/1.5 2!3 3@2 4? 5?0.3 6!"),
        [
            (Atom, "0"),
            (Modifier, "*"),
            (Modifier, "2"),
            (Whitespace, " "),
            (Atom, "1"),
            (Modifier, "/"),
            (Modifier, "1.5"),
            (Whitespace, " "),
            (Atom, "2"),
            (Modifier, "!"),
            (Modifier, "3"),
            (Whitespace, " "),
            (Atom, "3"),
            (Modifier, "@"),
            (Modifier, "2"),
            (Whitespace, " "),
            (Atom, "4"),
            (Modifier, "?"),
            (Whitespace, " "),
            (Atom, "5"),
            (Modifier, "?"),
            (Modifier, "0.3"),
            (Whitespace, " "),
            (Atom, "6"),
            (Modifier, "!"),
        ]
    );
    assert_eq!(
        classed("{0 1}%4 a ! 2"),
        [
            (Structure, "{"),
            (Atom, "0"),
            (Whitespace, " "),
            (Atom, "1"),
            (Structure, "}"),
            (Modifier, "%"),
            (Modifier, "4"),
            (Whitespace, " "),
            (Atom, "a"),
            (Whitespace, " "),
            (Modifier, "!"),
            (Whitespace, " "),
            (Atom, "2"),
        ],
        "a number after whitespace is an atom again"
    );
}

#[test]
fn a_euclid_group_is_a_modifier_and_its_comma_no_stack() {
    use Class::*;
    assert_eq!(
        classed("a(3, 8,-2), b"),
        [
            (Atom, "a"),
            (Modifier, "("),
            (Modifier, "3"),
            (Modifier, ","),
            (Whitespace, " "),
            (Modifier, "8"),
            (Modifier, ","),
            (Modifier, "-2"),
            (Modifier, ")"),
            (Structure, ","),
            (Whitespace, " "),
            (Atom, "b"),
        ]
    );
    assert_eq!(
        classed("a(3,8 [0, 1]"),
        [
            (Atom, "a"),
            (Modifier, "("),
            (Modifier, "3"),
            (Modifier, ","),
            (Modifier, "8"),
            (Whitespace, " "),
            (Structure, "["),
            (Atom, "0"),
            (Structure, ","),
            (Whitespace, " "),
            (Atom, "1"),
            (Structure, "]"),
        ],
        "an unclosed group ends at the first thing that cannot be in one"
    );
}

#[test]
fn what_is_not_mini_notation_is_unknown() {
    use Class::*;
    assert_eq!(
        classed("bd \"x\" 0:1 h4 c99 ) é"),
        [
            (Unknown, "bd"),
            (Whitespace, " "),
            (Unknown, "\""),
            (Unknown, "x"),
            (Unknown, "\""),
            (Whitespace, " "),
            (Atom, "0"),
            (Unknown, ":"),
            (Atom, "1"),
            (Whitespace, " "),
            (Unknown, "h4"),
            (Whitespace, " "),
            (Unknown, "c99"),
            (Whitespace, " "),
            (Unknown, ")"),
            (Whitespace, " "),
            (Unknown, "é"),
        ]
    );
}

#[test]
fn hand_written_patterns_agree_with_the_parser() {
    for src in [
        "0 [3 5] <7 ~> 2*2",
        "c4 eb3 f#2 cs c-1 -",
        "a _ _ b@3 c!3 d ! !",
        "0 .. 3 [1 .. -2]",
        "{0 1 2, 3 4}%8 a(3,8,2) b?0.3 c/1.5",
        "0 1 . 2 3 4 | 5",
        "  0  ",
        "",
    ] {
        assert!(parse(src).is_ok(), "{src:?}");
        assert_total(src);
        assert_agrees(src);
    }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 512, ..ProptestConfig::default() })]

    #[test]
    fn any_text_is_covered_by_contiguous_tokens(src in any::<String>()) {
        assert_total(&src);
    }

    #[test]
    fn mini_notation_shaped_text_is_covered_by_contiguous_tokens(
        src in "[0-9a-gA-Z#~_ \t\n.,|*/!@?%()<>\\[\\]{}\":-é]{0,48}"
    ) {
        assert_total(&src);
    }

    #[test]
    fn every_atom_and_rest_the_parser_finds_is_one_token(src in pattern_src()) {
        assert_agrees(&src);
    }
}
