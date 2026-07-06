//! Calculator provider (`= <expr>`).
//!
//! Evaluates arithmetic expressions with a small hand-rolled Pratt parser —
//! no `eval`, no shelling out, bounded recursion depth. Failures are silent
//! (an empty result list, never an error row): partial input like `1+` is
//! perfectly normal while the user is still typing.
//!
//! Grammar decisions:
//! - Precedence, loosest to tightest: `+ -` < `* / %` < unary minus < `^`.
//! - `^` is right-associative: `2^3^2 == 2^(3^2) == 512`.
//! - Unary minus binds looser than `^`, i.e. `-x^2 == -(x^2)` (standard
//!   math convention), while still binding tighter than `* / %`.
//!
//! Evaluation is two-stage. The Pratt evaluator above runs first and owns
//! every expression it can parse: its operator semantics are deterministic
//! and pinned by the tests here (`%` is modulo, `^` is right-associative)
//! and can never drift under a dependency upgrade. Only when it returns
//! `None` does [fend](https://docs.rs/fend-core) get a shot, adding unit
//! conversions ("5 feet in cm"), number bases ("0x2f"), extra constants and
//! arbitrary-precision arithmetic — power as a fallback, predictability for
//! everything that already worked.

use std::time::{Duration, Instant};

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;

use palette_core::{
    Action, ExecOutcome, ExecuteRequest, IconHint, Prefix, Provider, ProviderError, QueryContext,
    ResultItem,
};

/// Item-id namespace. The copied value is whatever follows it, so execute
/// needs no state: the id carries the formatted result.
const ID_PREFIX: &str = "calc:";

#[derive(Clone, Copy, Debug, Default)]
pub struct CalcProvider;

#[async_trait]
impl Provider for CalcProvider {
    fn id(&self) -> &'static str {
        "calc"
    }

    fn prefixes(&self) -> &'static [Prefix] {
        &[Prefix::Calc]
    }

    fn weight(&self, _prefix: Option<Prefix>) -> f32 {
        1.5
    }

    async fn query(
        &self,
        ctx: &QueryContext,
        _cancel: CancellationToken,
    ) -> Result<Vec<ResultItem>, ProviderError> {
        // Stage one: the Pratt evaluator, with its pinned operator
        // semantics. Stage two: fend, only for input Pratt rejects.
        let Some(display) = evaluate(&ctx.term)
            .map(format_result)
            .or_else(|| evaluate_fend(&ctx.term))
        else {
            // Evaluate-as-you-type: invalid/partial input is not an error.
            return Ok(vec![]);
        };
        let expr = ctx.term.split_whitespace().collect::<Vec<_>>().join(" ");
        Ok(vec![ResultItem {
            id: format!("{ID_PREFIX}{display}"),
            title: display,
            subtitle: Some(format!("{expr} — Enter copies to clipboard")),
            score: 1.0,
            provider_id: "calc".to_string(),
            icon: Some(IconHint::Named("accessories-calculator".into())),
            actions: vec![Action::new("copy", "Copy result")],
        }])
    }

    async fn execute(&self, req: &ExecuteRequest) -> Result<ExecOutcome, ProviderError> {
        if req.action_id == "copy"
            && let Some(value) = req.item_id.strip_prefix(ID_PREFIX)
        {
            // The app layer performs the actual clipboard write.
            return Ok(ExecOutcome::CopyToClipboard(value.to_string()));
        }
        Err(ProviderError::UnknownItem(format!(
            "{}/{}",
            req.item_id, req.action_id
        )))
    }
}

/// Maximum parser recursion depth (parentheses, function calls, prefix and
/// right-associative operator nesting). Deeper input is rejected instead of
/// risking stack exhaustion on adversarial queries.
const MAX_DEPTH: u32 = 64;

#[derive(Clone, Debug, PartialEq)]
enum Token {
    Num(f64),
    Ident(String),
    Plus,
    Minus,
    Star,
    Slash,
    Percent,
    Caret,
    LParen,
    RParen,
}

fn tokenize(input: &str) -> Option<Vec<Token>> {
    let mut tokens = Vec::new();
    let mut it = input.chars().peekable();
    while let Some(&c) = it.peek() {
        match c {
            c if c.is_whitespace() => {
                it.next();
            }
            '+' => {
                it.next();
                tokens.push(Token::Plus);
            }
            '-' => {
                it.next();
                tokens.push(Token::Minus);
            }
            '*' => {
                it.next();
                tokens.push(Token::Star);
            }
            '/' => {
                it.next();
                tokens.push(Token::Slash);
            }
            '%' => {
                it.next();
                tokens.push(Token::Percent);
            }
            '^' => {
                it.next();
                tokens.push(Token::Caret);
            }
            '(' => {
                it.next();
                tokens.push(Token::LParen);
            }
            ')' => {
                it.next();
                tokens.push(Token::RParen);
            }
            '0'..='9' | '.' => {
                let mut lit = String::new();
                let mut seen_dot = false;
                while let Some(&c) = it.peek() {
                    match c {
                        '0'..='9' => lit.push(c),
                        // `_` digit separators (1_000_000) are skipped.
                        '_' => {}
                        '.' if !seen_dot => {
                            seen_dot = true;
                            lit.push('.');
                        }
                        _ => break,
                    }
                    it.next();
                }
                // Rejects degenerate literals like a lone ".". A second dot
                // ("2..5") starts a new Num token, which the parser then
                // rejects as two adjacent operands.
                tokens.push(Token::Num(lit.parse().ok()?));
            }
            c if c.is_ascii_alphabetic() || c == '_' => {
                let mut name = String::new();
                while let Some(&c) = it.peek() {
                    if c.is_ascii_alphanumeric() || c == '_' {
                        name.push(c);
                        it.next();
                    } else {
                        break;
                    }
                }
                tokens.push(Token::Ident(name));
            }
            _ => return None,
        }
    }
    Some(tokens)
}

struct Parser<'a> {
    tokens: &'a [Token],
    pos: usize,
}

impl Parser<'_> {
    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.pos)
    }

    fn advance(&mut self) -> Option<Token> {
        let token = self.tokens.get(self.pos)?.clone();
        self.pos += 1;
        Some(token)
    }

    /// Pratt loop, evaluating as it parses. Binding powers (higher binds
    /// tighter): `+ -` (1,2) < `* / %` (3,4) < unary `+ -` (rbp 5) <
    /// `^` (7,6 — lbp > rbp makes it right-associative). Unary minus below
    /// `^` yields the standard convention `-x^2 == -(x^2)`.
    fn expr(&mut self, min_bp: u8, depth: u32) -> Option<f64> {
        if depth > MAX_DEPTH {
            return None;
        }
        let mut lhs = match self.advance()? {
            Token::Num(v) => v,
            Token::Ident(name) => {
                if self.peek() == Some(&Token::LParen) {
                    self.pos += 1; // consume '('
                    let arg = self.expr(0, depth + 1)?;
                    if self.advance()? != Token::RParen {
                        return None;
                    }
                    match name.as_str() {
                        "sqrt" => arg.sqrt(), // sqrt(<0) => NaN, rejected below
                        "abs" => arg.abs(),
                        "round" => arg.round(),
                        "floor" => arg.floor(),
                        "ceil" => arg.ceil(),
                        _ => return None,
                    }
                } else {
                    match name.as_str() {
                        "pi" => std::f64::consts::PI,
                        "e" => std::f64::consts::E,
                        _ => return None,
                    }
                }
            }
            Token::LParen => {
                let value = self.expr(0, depth + 1)?;
                if self.advance()? != Token::RParen {
                    return None;
                }
                value
            }
            Token::Minus => -self.expr(5, depth + 1)?,
            Token::Plus => self.expr(5, depth + 1)?,
            _ => return None,
        };

        loop {
            let (lbp, rbp) = match self.peek() {
                Some(Token::Plus | Token::Minus) => (1, 2),
                Some(Token::Star | Token::Slash | Token::Percent) => (3, 4),
                Some(Token::Caret) => (7, 6),
                _ => break,
            };
            if lbp < min_bp {
                break;
            }
            let op = self.advance()?;
            let rhs = self.expr(rbp, depth + 1)?;
            lhs = match op {
                Token::Plus => lhs + rhs,
                Token::Minus => lhs - rhs,
                Token::Star => lhs * rhs,
                Token::Slash => {
                    if rhs == 0.0 {
                        return None;
                    }
                    lhs / rhs
                }
                Token::Percent => {
                    if rhs == 0.0 {
                        return None;
                    }
                    lhs % rhs
                }
                Token::Caret => lhs.powf(rhs),
                _ => unreachable!("only infix operators reach the loop body"),
            };
        }
        Some(lhs)
    }
}

/// Evaluate an arithmetic expression. Returns `None` on any lexical, syntax,
/// or numeric failure (unknown identifier, unbalanced parens, division or
/// modulo by zero, non-finite result, nesting deeper than [`MAX_DEPTH`]) —
/// never panics, never errors loudly.
pub fn evaluate(expr: &str) -> Option<f64> {
    let tokens = tokenize(expr)?;
    if tokens.is_empty() {
        return None;
    }
    let mut parser = Parser {
        tokens: &tokens,
        pos: 0,
    };
    let value = parser.expr(0, 0)?;
    if parser.pos != tokens.len() {
        return None; // trailing tokens, e.g. ")2(" or "2..5"
    }
    value.is_finite().then_some(value)
}

/// Format a result without float noise: round to 12 significant digits, then
/// print the shortest decimal that round-trips ("0.3", "4", "341.333333333" —
/// never "0.30000000000000004", no trailing zeros or trailing dot).
pub fn format_result(v: f64) -> String {
    if v == 0.0 {
        return "0".to_string(); // also normalizes -0.0
    }
    // `{:.11e}` keeps 12 significant digits (one leading + 11 fractional
    // mantissa digits); re-parsing and Display-ing the rounded value yields
    // the shortest round-trip form with trailing zeros already stripped.
    let rounded: f64 = format!("{v:.11e}").parse().unwrap_or(v);
    rounded.to_string()
}

/// Evaluation budget for the fend fallback. Pathological input (huge
/// factorials, towering exponents) can burn CPU for a long time; fend's
/// interrupt hook checks this deadline so a query never runs much past it.
/// The broker's 150 ms per-provider timeout remains the outer safety net.
const FEND_TIMEOUT: Duration = Duration::from_millis(50);

/// Defensive input cap for the fend path. The Pratt path is bounded by
/// [`MAX_DEPTH`]; fend receives raw text, so bound it by length instead.
const FEND_MAX_INPUT: usize = 256;

/// Longest fend answer worth showing on a single palette row.
const FEND_MAX_OUTPUT: usize = 120;

/// Wall-clock deadline polled from fend's [`fend_core::Interrupt`] hook.
/// A plain `Instant` comparison needs no timer thread or shared atomics.
struct Deadline(Instant);

impl fend_core::Interrupt for Deadline {
    fn should_interrupt(&self) -> bool {
        Instant::now() >= self.0
    }
}

/// Stage-two evaluator: hand the expression to fend. Returns a displayable
/// answer, or `None` for anything not worth a row: oversized input, errors,
/// empty or multi-line output, absurdly long output, and echoes (fend
/// repeats some inputs back verbatim — `5 feet` evaluates to "5 feet" — and
/// an echo is not an answer).
///
/// One wrinkle: fend formats literals in their input base, so `0x2f` echoes
/// as "0x2f". An echoed input therefore gets a single retry with an explicit
/// `to decimal` conversion, which turns bare base literals into real answers
/// ("47") while true echoes still echo and are dropped. Both attempts share
/// one [`FEND_TIMEOUT`] deadline.
fn evaluate_fend(expr: &str) -> Option<String> {
    let expr = expr.trim();
    if expr.is_empty() || expr.len() > FEND_MAX_INPUT {
        return None;
    }
    let deadline = Deadline(Instant::now() + FEND_TIMEOUT);
    let answer = fend_eval_once(expr, &deadline)?;
    if answer != expr {
        return Some(answer);
    }
    let retried = fend_eval_once(&format!("{expr} to decimal"), &deadline)?;
    (retried != expr).then_some(retried)
}

/// Single fend evaluation with a fresh context (cheap; no shared state, and
/// no exchange-rate handler is installed, so currency input silently fails).
fn fend_eval_once(expr: &str, deadline: &Deadline) -> Option<String> {
    let mut ctx = fend_core::Context::new();
    let result = fend_core::evaluate_with_interrupt(expr, &mut ctx, deadline).ok()?;
    let answer = result.get_main_result().trim();
    if answer.is_empty() || answer.len() > FEND_MAX_OUTPUT || answer.contains('\n') {
        return None;
    }
    Some(answer.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn eval(expr: &str) -> f64 {
        evaluate(expr).unwrap_or_else(|| panic!("{expr:?} should evaluate"))
    }

    fn ctx(term: &str) -> QueryContext {
        QueryContext {
            query_id: 1,
            raw: format!("= {term}"),
            term: term.to_string(),
            prefix: Some(Prefix::Calc),
            max_results: 16,
        }
    }

    #[test]
    fn precedence() {
        assert_eq!(eval("2+3*4"), 14.0);
        assert_eq!(eval("(2+3)*4"), 20.0);
        assert_eq!(eval("2*(3+4)%5"), 4.0);
    }

    #[test]
    fn exponent_right_assoc_and_unary_minus() {
        assert_eq!(eval("2^3^2"), 512.0);
        assert_eq!(eval("-2^2"), -4.0);
        assert_eq!(eval("3--2"), 5.0);
        assert_eq!(eval("-(2+3)"), -5.0);
    }

    #[test]
    fn division_and_modulo() {
        assert_eq!(eval("7/2"), 3.5);
        assert_eq!(evaluate("1/0"), None);
        assert_eq!(evaluate("5%0"), None);
    }

    #[test]
    fn functions_and_constants() {
        assert_eq!(eval("sqrt(9)"), 3.0);
        assert_eq!(eval("abs(-4.5)"), 4.5);
        assert_eq!(eval("floor(2.9)"), 2.0);
        assert_eq!(eval("ceil(2.1)"), 3.0);
        assert_eq!(eval("round(2.5)"), 3.0);
        assert!((eval("pi") - std::f64::consts::PI).abs() < 1e-9);
    }

    #[test]
    fn digit_separators() {
        assert_eq!(eval("1_000_000/8"), 125_000.0);
    }

    #[test]
    fn invalid_input_fails_silently() {
        for expr in ["", "1+", "((", ")2(", "foo(3)", "2..5"] {
            assert_eq!(evaluate(expr), None, "{expr:?} should be rejected");
        }
    }

    #[test]
    fn formatting_has_no_float_noise() {
        assert_eq!(format_result(0.1 + 0.2), "0.3");
        assert_eq!(format_result(4.0), "4");
        assert_eq!(format_result(341.333_333_333_333_3), "341.333333333");
        assert_eq!(format_result(8_294_400.0), "8294400");
    }

    #[test]
    fn depth_cap_rejects_deep_nesting() {
        let expr = format!("{}1{}", "(".repeat(100), ")".repeat(100));
        assert_eq!(evaluate(&expr), None);
    }

    #[tokio::test]
    async fn query_returns_single_result() {
        let items = CalcProvider
            .query(&ctx("2+2"), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(items.len(), 1);
        let item = &items[0];
        assert_eq!(item.title, "4");
        assert_eq!(item.id, "calc:4");
        assert_eq!(item.provider_id, "calc");
        assert_eq!(item.actions.len(), 1);
        assert_eq!(item.actions[0].id, "copy");
    }

    #[tokio::test]
    async fn query_is_silent_on_partial_input() {
        let items = CalcProvider
            .query(&ctx("1+"), CancellationToken::new())
            .await
            .unwrap();
        assert!(items.is_empty());
    }

    #[tokio::test]
    async fn execute_copy_returns_clipboard_outcome() {
        let outcome = CalcProvider
            .execute(&ExecuteRequest {
                item_id: "calc:4".into(),
                action_id: "copy".into(),
                provider_id: "calc".into(),
                query_id: 1,
            })
            .await
            .unwrap();
        assert_eq!(outcome, ExecOutcome::CopyToClipboard("4".into()));
    }

    #[tokio::test]
    async fn execute_unknown_action_errors() {
        let result = CalcProvider
            .execute(&ExecuteRequest {
                item_id: "calc:4".into(),
                action_id: "open".into(),
                provider_id: "calc".into(),
                query_id: 1,
            })
            .await;
        assert!(matches!(result, Err(ProviderError::UnknownItem(_))));
    }

    // --- stage two: fend fallback ---

    /// Query the provider and unwrap the single row it must produce.
    async fn single(term: &str) -> ResultItem {
        let items = CalcProvider
            .query(&ctx(term), CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(items.len(), 1, "{term:?} should yield exactly one row");
        items.into_iter().next().unwrap()
    }

    #[tokio::test]
    async fn fend_unit_conversion() {
        let item = single("5 feet in cm").await;
        assert!(item.title.contains("152.4"), "got {:?}", item.title);
        // Fend rows keep the provider's row shape: echoed expression in the
        // subtitle, id carrying the copyable display string.
        assert!(
            item.subtitle
                .as_deref()
                .is_some_and(|s| s.contains("5 feet in cm")),
            "subtitle should echo the expression: {:?}",
            item.subtitle
        );
        assert_eq!(item.id, format!("calc:{}", item.title));
        assert_eq!(item.actions.len(), 1);
        assert_eq!(item.actions[0].id, "copy");
    }

    #[tokio::test]
    async fn fend_hex_literal_converts_to_decimal() {
        // Fend alone echoes "0x2f" (it keeps the input base); the provider's
        // `to decimal` retry turns the bare literal into an actual answer.
        assert_eq!(single("0x2f").await.title, "47");
    }

    #[tokio::test]
    async fn fend_binary_size_conversion() {
        let item = single("1GiB in MB").await;
        assert!(item.title.contains("1073"), "got {:?}", item.title);
    }

    #[tokio::test]
    async fn sqrt_is_still_served_by_pratt() {
        // Pratt answers first: 12-significant-digit format_result shape,
        // not fend's "approx. 1.4142135624".
        assert_eq!(single("sqrt(2)").await.title, "1.41421356237");
    }

    #[tokio::test]
    async fn exponent_chain_is_still_pratt() {
        assert_eq!(single("2^3^2").await.title, "512");
    }

    #[tokio::test]
    async fn percent_is_still_modulo() {
        // The key regression guard: expressions the Pratt grammar accepts
        // never reach fend, so `%` keeps its documented modulo semantics.
        assert_eq!(single("14 % 5").await.title, "4");
    }

    #[tokio::test]
    async fn garbage_still_yields_nothing() {
        let items = CalcProvider
            .query(&ctx("xyzzy foo"), CancellationToken::new())
            .await
            .unwrap();
        assert!(items.is_empty());
    }

    #[test]
    fn fend_echo_is_rejected() {
        // "5 feet" fend-evaluates to "5 feet" verbatim (and so does its
        // `to decimal` retry): an echo is not an answer, so no row.
        assert_eq!(evaluate_fend("5 feet"), None);
    }

    #[test]
    fn fend_rejects_oversized_input() {
        assert_eq!(evaluate_fend(&"9".repeat(FEND_MAX_INPUT + 1)), None);
    }
}
