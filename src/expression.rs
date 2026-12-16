//! A small subset of the QGIS expression language (QgsExpression), enough for
//! rule-based renderers, WMS FILTER and WFS EXP_FILTER:
//! `"field" = 'x' AND "pop" >= 1e6 OR "name" IN ('a','b') OR "x" IS NULL OR "n" LIKE 'No%'`
//! plus arithmetic, `||` and a handful of functions.

use std::borrow::Cow;

use anyhow::{Result, anyhow, bail};
use indexmap::IndexMap;
use serde_json::Value;

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Num(f64),
    Str(String),
    Ident(String),
    Field(String),
    Op(&'static str),
    LParen,
    RParen,
    Comma,
}

#[derive(Debug, Clone)]
pub enum Expr {
    Lit(Value),
    Field(String),
    Unary(&'static str, Box<Expr>),
    Binary(&'static str, Box<Expr>, Box<Expr>),
    In(Box<Expr>, Vec<Expr>, bool),
    IsNull(Box<Expr>, bool),
    Call(String, Vec<Expr>),
}

fn lex(s: &str) -> Result<Vec<Tok>> {
    let c: Vec<char> = s.chars().collect();
    let mut i = 0;
    let mut out = vec![];
    while i < c.len() {
        let ch = c[i];
        if ch.is_whitespace() {
            i += 1;
        } else if ch == '\'' || ch == '"' {
            let q = ch;
            let mut v = String::new();
            i += 1;
            loop {
                if i >= c.len() {
                    bail!("unterminated quote in expression");
                }
                if c[i] == q {
                    if i + 1 < c.len() && c[i + 1] == q {
                        v.push(q);
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                if c[i] == '\\' && i + 1 < c.len() {
                    i += 1;
                }
                v.push(c[i]);
                i += 1;
            }
            out.push(if q == '\'' {
                Tok::Str(v)
            } else {
                Tok::Field(v)
            });
        } else if ch.is_ascii_digit()
            || (ch == '.' && c.get(i + 1).is_some_and(|d| d.is_ascii_digit()))
        {
            let st = i;
            while i < c.len()
                && (c[i].is_ascii_alphanumeric()
                    || c[i] == '.'
                    || ((c[i] == '-' || c[i] == '+') && matches!(c[i - 1], 'e' | 'E')))
            {
                i += 1;
            }
            let t: String = c[st..i].iter().collect();
            out.push(Tok::Num(
                t.parse().map_err(|_| anyhow!("bad number '{t}'"))?,
            ));
        } else if ch.is_alphabetic() || ch == '_' || ch == '$' || ch == '@' {
            let st = i;
            while i < c.len()
                && (c[i].is_alphanumeric() || c[i] == '_' || c[i] == '$' || c[i] == '@')
            {
                i += 1;
            }
            out.push(Tok::Ident(c[st..i].iter().collect()));
        } else {
            let two: String = c[i..(i + 2).min(c.len())].iter().collect();
            let op = match two.as_str() {
                "<>" => Some("<>"),
                "!=" => Some("<>"),
                "<=" => Some("<="),
                ">=" => Some(">="),
                "||" => Some("||"),
                _ => None,
            };
            if let Some(op) = op {
                out.push(Tok::Op(op));
                i += 2;
                continue;
            }
            out.push(match ch {
                '(' => Tok::LParen,
                ')' => Tok::RParen,
                ',' => Tok::Comma,
                '=' => Tok::Op("="),
                '<' => Tok::Op("<"),
                '>' => Tok::Op(">"),
                '+' => Tok::Op("+"),
                '-' => Tok::Op("-"),
                '*' => Tok::Op("*"),
                '/' => Tok::Op("/"),
                '%' => Tok::Op("%"),
                _ => bail!("unexpected character '{ch}' in expression"),
            });
            i += 1;
        }
    }
    Ok(out)
}

/// Deepest expression tree parsed. Parsing and evaluation recurse per level, so thousands of nested
/// `(` would overflow the stack and abort the server. Counts nesting plus left-associative links
/// (`a OR b OR c` is three deep), capping long chains too. A 2 MiB stack (tokio's blocking threads)
/// holds ~200 nested `(` in debug, 800+ in release.
const MAX_DEPTH: usize = 128;

struct Parser {
    t: Vec<Tok>,
    p: usize,
    depth: usize,
}

impl Parser {
    fn peek(&self) -> Option<&Tok> {
        self.t.get(self.p)
    }
    fn kw(&self, k: &str) -> bool {
        matches!(self.peek(), Some(Tok::Ident(s)) if s.eq_ignore_ascii_case(k))
    }
    fn kw2(&self, a: &str, b: &str) -> bool {
        self.kw(a)
            && matches!(self.t.get(self.p + 1), Some(Tok::Ident(s)) if s.eq_ignore_ascii_case(b))
    }
    fn op(&self, o: &str) -> bool {
        matches!(self.peek(), Some(Tok::Op(x)) if *x == o)
    }
    fn enter(&mut self) -> Result<()> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            bail!("expression nested more than {MAX_DEPTH} levels deep");
        }
        Ok(())
    }
    fn expect(&mut self, t: Tok) -> Result<()> {
        if self.peek() == Some(&t) {
            self.p += 1;
            Ok(())
        } else {
            bail!("expected {t:?} in expression")
        }
    }
    fn or(&mut self) -> Result<Expr> {
        let d = self.depth;
        let mut l = self.and()?;
        while self.kw("OR") {
            self.p += 1;
            self.enter()?;
            l = Expr::Binary("OR", Box::new(l), Box::new(self.and()?));
        }
        self.depth = d;
        Ok(l)
    }
    fn and(&mut self) -> Result<Expr> {
        let d = self.depth;
        let mut l = self.not()?;
        while self.kw("AND") {
            self.p += 1;
            self.enter()?;
            l = Expr::Binary("AND", Box::new(l), Box::new(self.not()?));
        }
        self.depth = d;
        Ok(l)
    }
    fn not(&mut self) -> Result<Expr> {
        if self.kw("NOT") {
            self.p += 1;
            self.enter()?;
            let e = Expr::Unary("NOT", Box::new(self.not()?));
            self.depth -= 1;
            return Ok(e);
        }
        self.cmp()
    }
    fn list(&mut self) -> Result<Vec<Expr>> {
        self.expect(Tok::LParen)?;
        self.enter()?;
        let mut v = vec![];
        if self.peek() != Some(&Tok::RParen) {
            loop {
                v.push(self.or()?);
                if self.peek() == Some(&Tok::Comma) {
                    self.p += 1;
                } else {
                    break;
                }
            }
        }
        self.expect(Tok::RParen)?;
        self.depth -= 1;
        Ok(v)
    }
    fn cmp(&mut self) -> Result<Expr> {
        let l = self.concat()?;
        for o in ["=", "<>", "<=", ">=", "<", ">"] {
            if self.op(o) {
                self.p += 1;
                return Ok(Expr::Binary(o, Box::new(l), Box::new(self.concat()?)));
            }
        }
        for k in ["LIKE", "ILIKE"] {
            if self.kw(k) {
                self.p += 1;
                let name = if k == "LIKE" { "LIKE" } else { "ILIKE" };
                return Ok(Expr::Binary(name, Box::new(l), Box::new(self.concat()?)));
            }
        }
        if self.kw("IN") {
            self.p += 1;
            return Ok(Expr::In(Box::new(l), self.list()?, false));
        }
        if self.kw2("NOT", "IN") {
            self.p += 2;
            return Ok(Expr::In(Box::new(l), self.list()?, true));
        }
        if self.kw("IS") {
            self.p += 1;
            let neg = if self.kw("NOT") {
                self.p += 1;
                true
            } else {
                false
            };
            if self.kw("NULL") {
                self.p += 1;
                return Ok(Expr::IsNull(Box::new(l), neg));
            }
            // QGIS IS / IS NOT are null-safe: NULL IS NOT 'U' is true, not NULL.
            let r = self.concat()?;
            let e = Expr::Binary("IS", Box::new(l), Box::new(r));
            return Ok(if neg {
                Expr::Unary("NOT", Box::new(e))
            } else {
                e
            });
        }
        Ok(l)
    }
    fn concat(&mut self) -> Result<Expr> {
        let d = self.depth;
        let mut l = self.add()?;
        while self.op("||") {
            self.p += 1;
            self.enter()?;
            l = Expr::Binary("||", Box::new(l), Box::new(self.add()?));
        }
        self.depth = d;
        Ok(l)
    }
    fn add(&mut self) -> Result<Expr> {
        let d = self.depth;
        let mut l = self.mul()?;
        loop {
            let o = if self.op("+") {
                "+"
            } else if self.op("-") {
                "-"
            } else {
                break;
            };
            self.p += 1;
            self.enter()?;
            l = Expr::Binary(o, Box::new(l), Box::new(self.mul()?));
        }
        self.depth = d;
        Ok(l)
    }
    fn mul(&mut self) -> Result<Expr> {
        let d = self.depth;
        let mut l = self.unary()?;
        loop {
            let o = if self.op("*") {
                "*"
            } else if self.op("/") {
                "/"
            } else if self.op("%") {
                "%"
            } else {
                break;
            };
            self.p += 1;
            self.enter()?;
            l = Expr::Binary(o, Box::new(l), Box::new(self.unary()?));
        }
        self.depth = d;
        Ok(l)
    }
    fn unary(&mut self) -> Result<Expr> {
        if self.op("-") {
            self.p += 1;
            self.enter()?;
            let e = Expr::Unary("-", Box::new(self.unary()?));
            self.depth -= 1;
            return Ok(e);
        }
        self.primary()
    }
    fn primary(&mut self) -> Result<Expr> {
        let t = self
            .peek()
            .cloned()
            .ok_or_else(|| anyhow!("unexpected end of expression"))?;
        self.p += 1;
        Ok(match t {
            Tok::Num(n) => Expr::Lit(serde_json::json!(n)),
            Tok::Str(s) => Expr::Lit(Value::String(s)),
            Tok::Field(f) => Expr::Field(f),
            Tok::LParen => {
                self.enter()?;
                let e = self.or()?;
                self.expect(Tok::RParen)?;
                self.depth -= 1;
                e
            }
            Tok::Ident(id) => match id.to_ascii_uppercase().as_str() {
                "TRUE" => Expr::Lit(Value::Bool(true)),
                "FALSE" => Expr::Lit(Value::Bool(false)),
                "NULL" => Expr::Lit(Value::Null),
                _ if self.peek() == Some(&Tok::LParen) => {
                    Expr::Call(id.to_ascii_lowercase(), self.list()?)
                }
                _ => Expr::Field(id),
            },
            other => bail!("unexpected token {other:?} in expression"),
        })
    }
}

/// Feature attributes by field name. FxHash: rule filters look fields up per feature and
/// SipHash took ~10% of a dense lag21 render; keys are schema names, not untrusted input.
pub type Attrs = IndexMap<String, Value, rustc_hash::FxBuildHasher>;

/// Geometry measures QGIS evaluates from the feature geometry. Not attributes: render::
/// features_for_drawing injects them, else they read NULL (lag04 lake `$area >` rules dropped all).
pub const MEASURE_VARS: [&str; 3] = ["$area", "$length", "$perimeter"];

pub fn is_measure_var(f: &str) -> bool {
    MEASURE_VARS.iter().any(|m| m.eq_ignore_ascii_case(f))
}

impl Expr {
    /// Whether the expression reads `$area`, `$length` or `$perimeter`.
    pub fn reads_measures(&self) -> bool {
        match self {
            Expr::Lit(_) => false,
            Expr::Field(f) => is_measure_var(f),
            Expr::Unary(_, e) | Expr::IsNull(e, _) => e.reads_measures(),
            Expr::Binary(_, l, r) => l.reads_measures() || r.reads_measures(),
            Expr::In(e, list, _) => e.reads_measures() || list.iter().any(Expr::reads_measures),
            Expr::Call(_, args) => args.iter().any(Expr::reads_measures),
        }
    }

    /// A constant (data-defined "static value"); numbers are kept numeric.
    pub fn literal(v: &str) -> Expr {
        match v.trim().parse::<f64>() {
            Ok(n) => Expr::Lit(serde_json::json!(n)),
            Err(_) => Expr::Lit(Value::String(v.to_string())),
        }
    }

    /// A field reference (data-defined "field").
    pub fn field(name: &str) -> Expr {
        Expr::Field(name.to_string())
    }

    pub fn parse(s: &str) -> Result<Expr> {
        let mut p = Parser {
            t: lex(s)?,
            p: 0,
            depth: 0,
        };
        let e = p.or()?;
        if p.p != p.t.len() {
            bail!("unexpected trailing tokens in expression '{s}'");
        }
        Ok(e)
    }

    /// Collect the fields this expression reads; false when its value can depend on
    /// more than those fields' values (attribute(name), random or clock functions).
    pub fn fields(&self, out: &mut Vec<String>) -> bool {
        match self {
            Expr::Lit(_) => true,
            // Per-feature geometry values: memoising rules on them would only churn RULE_CACHE.
            Expr::Field(f) if is_measure_var(f) => false,
            Expr::Field(f) => {
                if !out.contains(f) {
                    out.push(f.clone());
                }
                true
            }
            Expr::Unary(_, e) | Expr::IsNull(e, _) => e.fields(out),
            Expr::Binary(_, l, r) => l.fields(out) & r.fields(out),
            Expr::In(e, list, _) => list.iter().fold(e.fields(out), |ok, x| x.fields(out) & ok),
            Expr::Call(f, args) => {
                let pure = !matches!(f.as_str(), "attribute" | "now" | "uuid" | "$uuid")
                    && !f.starts_with("rand");
                args.iter().fold(pure, |ok, x| x.fields(out) & ok)
            }
        }
    }

    pub fn matches(&self, attrs: &Attrs) -> bool {
        truthy(&self.eval_cow(attrs))
    }

    /// Literals and fields borrowed rather than cloned: rule filters run per feature.
    fn eval_cow<'a>(&'a self, a: &'a Attrs) -> Cow<'a, Value> {
        match self {
            Expr::Lit(v) => Cow::Borrowed(v),
            Expr::Field(f) => Cow::Borrowed(field_value(a, f)),
            _ => Cow::Owned(self.eval(a)),
        }
    }

    pub fn eval(&self, a: &Attrs) -> Value {
        match self {
            Expr::Lit(v) => v.clone(),
            Expr::Field(f) => field_value(a, f).clone(),
            Expr::Unary("NOT", e) => match e.eval(a) {
                Value::Null => Value::Null,
                v => Value::Bool(!truthy(&v)),
            },
            Expr::Unary(_, e) => num(&e.eval(a))
                .map(|n| serde_json::json!(-n))
                .unwrap_or(Value::Null),
            Expr::IsNull(e, neg) => Value::Bool(e.eval_cow(a).is_null() != *neg),
            Expr::In(e, list, neg) => {
                let v = e.eval_cow(a);
                if v.is_null() {
                    return Value::Null;
                }
                let found = list
                    .iter()
                    .any(|x| compare(&v, &x.eval_cow(a)) == Some(std::cmp::Ordering::Equal));
                Value::Bool(found != *neg)
            }
            Expr::Binary(op, l, r) => {
                let (lv, rv) = (l.eval_cow(a), r.eval_cow(a));
                match *op {
                    "AND" => match (truthy_opt(&lv), truthy_opt(&rv)) {
                        (Some(false), _) | (_, Some(false)) => Value::Bool(false),
                        (Some(true), Some(true)) => Value::Bool(true),
                        _ => Value::Null,
                    },
                    "OR" => match (truthy_opt(&lv), truthy_opt(&rv)) {
                        (Some(true), _) | (_, Some(true)) => Value::Bool(true),
                        (Some(false), Some(false)) => Value::Bool(false),
                        _ => Value::Null,
                    },
                    "||" => {
                        if lv.is_null() || rv.is_null() {
                            Value::Null
                        } else {
                            Value::String(to_str(&lv) + &to_str(&rv))
                        }
                    }
                    "IS" => Value::Bool(match (lv.is_null(), rv.is_null()) {
                        (true, true) => true,
                        (false, false) => compare(&lv, &rv) == Some(std::cmp::Ordering::Equal),
                        _ => false,
                    }),
                    "LIKE" | "ILIKE" => {
                        if lv.is_null() || rv.is_null() {
                            return Value::Null;
                        }
                        Value::Bool(like(&to_str(&lv), &to_str(&rv), *op == "ILIKE"))
                    }
                    "+" | "-" | "*" | "/" | "%" => match (num(&lv), num(&rv)) {
                        (Some(x), Some(y)) => {
                            let v = match *op {
                                "+" => x + y,
                                "-" => x - y,
                                "*" => x * y,
                                "/" if y != 0.0 => x / y,
                                "%" if y != 0.0 => x % y,
                                _ => return Value::Null,
                            };
                            serde_json::json!(v)
                        }
                        _ if *op == "+" && lv.is_string() && rv.is_string() => {
                            Value::String(to_str(&lv) + &to_str(&rv))
                        }
                        _ => Value::Null,
                    },
                    cmp_op => {
                        if lv.is_null() || rv.is_null() {
                            return Value::Null;
                        }
                        let Some(o) = compare(&lv, &rv) else {
                            return Value::Null;
                        };
                        use std::cmp::Ordering::*;
                        Value::Bool(match cmp_op {
                            "=" => o == Equal,
                            "<>" => o != Equal,
                            "<" => o == Less,
                            ">" => o == Greater,
                            "<=" => o != Greater,
                            ">=" => o != Less,
                            _ => false,
                        })
                    }
                }
            }
            Expr::Call(f, args) => {
                let v: Vec<Value> = args.iter().map(|e| e.eval(a)).collect();
                let first = v.first().cloned().unwrap_or(Value::Null);
                match f.as_str() {
                    "lower" => first
                        .as_str()
                        .map(|s| Value::String(s.to_lowercase()))
                        .unwrap_or(Value::Null),
                    "upper" => first
                        .as_str()
                        .map(|s| Value::String(s.to_uppercase()))
                        .unwrap_or(Value::Null),
                    "length" => first
                        .as_str()
                        .map(|s| serde_json::json!(s.chars().count()))
                        .unwrap_or(Value::Null),
                    "coalesce" => v.into_iter().find(|x| !x.is_null()).unwrap_or(Value::Null),
                    "to_string" | "tostring" => {
                        if first.is_null() {
                            Value::Null
                        } else {
                            Value::String(to_str(&first))
                        }
                    }
                    "to_int" | "toint" => num(&first)
                        .map(|n| serde_json::json!(n.trunc() as i64))
                        .unwrap_or(Value::Null),
                    "to_real" | "toreal" => num(&first)
                        .map(|n| serde_json::json!(n))
                        .unwrap_or(Value::Null),
                    "abs" => num(&first)
                        .map(|n| serde_json::json!(n.abs()))
                        .unwrap_or(Value::Null),
                    // lag08 sounding labels: floor("dybde"), floor("dybde" * 10) / 10.
                    "floor" => num(&first)
                        .map(|n| serde_json::json!(n.floor()))
                        .unwrap_or(Value::Null),
                    "ceil" => num(&first)
                        .map(|n| serde_json::json!(n.ceil()))
                        .unwrap_or(Value::Null),
                    "round" => {
                        let places = v.get(1).and_then(num).unwrap_or(0.0) as i32;
                        num(&first)
                            .map(|n| {
                                serde_json::json!(
                                    (n * 10f64.powi(places)).round() / 10f64.powi(places)
                                )
                            })
                            .unwrap_or(Value::Null)
                    }
                    "concat" => {
                        Value::String(v.iter().filter(|x| !x.is_null()).map(to_str).collect())
                    }
                    "attribute" => first
                        .as_str()
                        .and_then(|n| a.get(n).cloned())
                        .unwrap_or(Value::Null),
                    _ => Value::Null,
                }
            }
        }
    }
}

fn truthy_opt(v: &Value) -> Option<bool> {
    if v.is_null() { None } else { Some(truthy(v)) }
}

pub fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty() && num(v).is_none_or(|f| f != 0.0),
        _ => true,
    }
}

pub fn num(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse().ok(),
        Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        _ => None,
    }
}

static NULL: Value = Value::Null;

/// A field by name, falling back to a case-insensitive match (QGIS field names are).
pub(crate) fn field_value<'a>(a: &'a Attrs, f: &str) -> &'a Value {
    a.get(f)
        .or_else(|| {
            a.iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(f))
                .map(|(_, v)| v)
        })
        .unwrap_or(&NULL)
}

pub fn to_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => String::new(),
        Value::Number(n) => match (n.as_i64(), n.as_f64()) {
            (Some(i), _) => i.to_string(),
            (_, Some(f)) if f.fract() == 0.0 && f.abs() < 1e15 => format!("{}", f as i64),
            _ => n.to_string(),
        },
        other => other.to_string(),
    }
}

/// Numeric comparison when both sides are numeric, string comparison otherwise.
pub fn compare(a: &Value, b: &Value) -> Option<std::cmp::Ordering> {
    if let (Value::String(x), Value::String(y)) = (a, b) {
        return Some(x.cmp(y));
    }
    let numeric = |v: &Value| matches!(v, Value::Number(_) | Value::Bool(_));
    if (numeric(a) || numeric(b))
        && let (Some(x), Some(y)) = (num(a), num(b))
    {
        return x.partial_cmp(&y);
    }
    Some(to_str(a).cmp(&to_str(b)))
}

fn like(s: &str, pat: &str, ci: bool) -> bool {
    let (s, pat): (Vec<char>, Vec<char>) = if ci {
        (
            s.to_lowercase().chars().collect(),
            pat.to_lowercase().chars().collect(),
        )
    } else {
        (s.chars().collect(), pat.chars().collect())
    };
    // Iterative wildcard match: on a mismatch, backtrack only to the last `%` and let it
    // swallow one more char. O(len(s) * len(pat)) worst case; the naive recursive form is
    // exponential in the number of `%` ('%%%%%%%%zz' hung a request for minutes).
    let (mut i, mut j) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while i < s.len() {
        if j < pat.len() && (pat[j] == '_' || pat[j] == s[i]) && pat[j] != '%' {
            i += 1;
            j += 1;
        } else if j < pat.len() && pat[j] == '%' {
            star = Some((j, i));
            j += 1;
        } else if let Some((sj, si)) = star {
            j = sj + 1;
            i = si + 1;
            star = Some((sj, si + 1));
        } else {
            return false;
        }
    }
    pat[j..].iter().all(|&c| c == '%')
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn attrs() -> Attrs {
        let mut a = Attrs::default();
        a.insert("NAME".into(), json!("Norway"));
        a.insert("pop".into(), json!(5_400_000));
        a.insert("note".into(), Value::Null);
        a
    }

    #[test]
    fn measure_vars_are_detected_and_not_memoised() {
        // lag04_Europa eu_F_lakeresa 1:2M-3M rule.
        let e = Expr::parse(" $area > 10000000").unwrap();
        assert!(e.reads_measures());
        let mut f = vec![];
        assert!(!e.fields(&mut f));
        assert!(!Expr::parse(r#""pop" > 1"#).unwrap().reads_measures());
        let mut a = attrs();
        assert!(!e.matches(&a)); // NULL without injection: the original bug.
        a.insert("$area".into(), json!(5.65e9)); // Vänern
        assert!(e.matches(&a));
    }

    #[test]
    fn evaluates_common_filters() {
        let a = attrs();
        for (e, want) in [
            (r#""NAME" = 'Norway'"#, true),
            (r#""NAME" = 'Sweden'"#, false),
            (r#""pop" > 5e6 AND "NAME" LIKE 'Nor%'"#, true),
            (r#""NAME" IN ('Sweden', 'Norway')"#, true),
            (r#""NAME" NOT IN ('Norway')"#, false),
            (r#""note" IS NULL"#, true),
            (r#""note" IS NOT NULL OR "pop" / 2 = 2700000"#, true),
            (r#"lower("NAME") = 'norway'"#, true),
            (r#"NOT ("pop" < 100)"#, true),
            (r#""NAME" || '!' = 'Norway!'"#, true),
            ("name ILIKE 'NOR_AY'", true),
            // Null-safe IS / IS NOT (lag21 AnnenBygning has medium NULL).
            (r#""note" IS NOT 'U'"#, true),
            (r#""note" IS 'U'"#, false),
            (r#""NAME" IS NOT 'Norway'"#, false),
            (r#""NAME" IS 'Norway'"#, true),
            (r#""note" IS "note""#, true),
            (r#""note" = 'U'"#, false),
        ] {
            assert_eq!(Expr::parse(e).unwrap().matches(&a), want, "{e}");
        }
    }

    #[test]
    fn evaluates_floor_and_ceil() {
        let mut a = Attrs::default();
        a.insert("dybde".into(), json!(2.47));
        for (e, want) in [
            (r#"floor("dybde")"#, "2"),
            (r#"floor("dybde" * 10) / 10"#, "2.4"),
            (r#"ceil("dybde")"#, "3"),
        ] {
            assert_eq!(to_str(&Expr::parse(e).unwrap().eval(&a)), want, "{e}");
        }
    }

    #[test]
    fn rejects_garbage() {
        assert!(Expr::parse("\"a\" = ").is_err());
        assert!(Expr::parse("'unterminated").is_err());
    }

    #[test]
    fn rejects_deep_nesting_without_overflowing() {
        // Each of these used to recurse once per level and abort the process.
        for e in [
            format!("{}1{}", "(".repeat(20_000), ")".repeat(20_000)),
            format!("{}TRUE", "NOT ".repeat(20_000)),
            format!("{}1", "- ".repeat(20_000)),
            format!("1{}", " + 1".repeat(20_000)),
            format!("lower({}'a'{})", "lower(".repeat(9_999), ")".repeat(9_999)),
        ] {
            assert!(Expr::parse(&e).is_err());
        }
        // Expressions right at the limit parse and evaluate on a tokio blocking thread's
        // 2 MiB stack, even in debug builds.
        let n = MAX_DEPTH - 1;
        let ok = format!("{}1{} = 1", "(".repeat(n), ")".repeat(n));
        let ors = vec![r#""NAME" = 'x'"#; MAX_DEPTH].join(" OR ");
        std::thread::Builder::new()
            .stack_size(2 * 1024 * 1024)
            .spawn(move || {
                assert!(Expr::parse(&ok).unwrap().matches(&attrs()));
                assert!(!Expr::parse(&ors).unwrap().matches(&attrs()));
            })
            .unwrap()
            .join()
            .unwrap();
    }

    #[test]
    fn like_matches_wildcards_in_linear_time() {
        for (s, p, want) in [
            ("Norway", "Nor%", true),
            ("Norway", "%way", true),
            ("Norway", "%or%a_", true),
            ("Norway", "N_r_a_", true),
            ("Norway", "N%y%", true),
            ("Norway", "%", true),
            ("", "%", true),
            ("", "", true),
            ("", "_", false),
            ("Norway", "Nor", false),
            ("Norway", "%x%", false),
            ("abab", "%ab", true),
            ("aXbXc", "a%b%c", true),
            ("aXbXc", "a%c%b", false),
        ] {
            assert_eq!(like(s, p, false), want, "{s} LIKE {p}");
        }
        let s = "a".repeat(5_000);
        assert!(!like(&s, &format!("{}zz", "%".repeat(40)), false));
    }
}
