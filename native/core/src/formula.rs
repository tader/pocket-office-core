//! Spreadsheet formula engine for Sheet.
//!
//! Grid: columns A–Z, rows 1–100. Values are typed (number, text, bool, empty, error).
//! Error codes keep the Dutch names the app already used; the newer ones follow Dutch Excel:
//! `#GETAL` (number error, also division by zero), `#CYCLUS` (circular reference),
//! `#FORMULE` (syntax/arity), `#BEREIK` (reference outside the grid), `#NAAM` (unknown name),
//! `#WAARDE` (wrong value type) and `#N/B` (not found).
//! Dependencies are followed while evaluating, so cycles through INDIRECT/OFFSET are detected too.
use chrono::{Datelike, Duration, NaiveDate, Timelike};
use serde_json::{json, Map, Value as Json};
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};

pub const COLS: u8 = 26;
pub const ROWS: u16 = 100;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// #GETAL: invalid number, overflow, or division by zero (#DIV/0, #NUM).
    Num,
    /// #BEREIK: reference outside A1:Z100 (#REF).
    Ref,
    /// #NAAM: unknown function or name (#NAME).
    Name,
    /// #WAARDE: wrong value type (#VALUE).
    Value,
    /// #CYCLUS: circular reference (#CYCLE).
    Cycle,
    /// #FORMULE: syntax error or wrong number of arguments.
    Parse,
    /// #N/B: lookup found nothing (#N/A).
    NA,
}
impl Error {
    pub fn code(self) -> &'static str {
        match self {
            Error::Num => "#GETAL",
            Error::Ref => "#BEREIK",
            Error::Name => "#NAAM",
            Error::Value => "#WAARDE",
            Error::Cycle => "#CYCLUS",
            Error::Parse => "#FORMULE",
            Error::NA => "#N/B",
        }
    }
}
const DIV0: Error = Error::Num;

#[derive(Clone, Debug, PartialEq)]
pub enum Val {
    Num(f64),
    Text(String),
    Bool(bool),
    Empty,
    Err(Error),
}
impl Val {
    /// Display text: numbers in plain invariant notation, bools as TRUE/FALSE, errors by code.
    pub fn display(&self) -> String {
        match self {
            Val::Num(n) => fmt_num(*n),
            Val::Text(s) => s.clone(),
            Val::Bool(b) => if *b { "TRUE" } else { "FALSE" }.into(),
            Val::Empty => String::new(),
            Val::Err(e) => e.code().into(),
        }
    }
    pub fn kind(&self) -> &'static str {
        match self {
            Val::Num(_) => "n",
            Val::Text(_) => "s",
            Val::Bool(_) => "b",
            Val::Empty => "z",
            Val::Err(_) => "e",
        }
    }
}

type R<T> = Result<T, Error>;
type Cell = (u8, u16);

/// Inclusive rectangle, 0-based column and row.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Rng {
    c1: u8,
    r1: u16,
    c2: u8,
    r2: u16,
}
impl Rng {
    fn one((c, r): Cell) -> Rng {
        Rng { c1: c, r1: r, c2: c, r2: r }
    }
    fn rows(&self) -> usize {
        (self.r2 - self.r1) as usize + 1
    }
    fn cols(&self) -> usize {
        (self.c2 - self.c1) as usize + 1
    }
    fn at(&self, row: usize, col: usize) -> Cell {
        (self.c1 + col as u8, self.r1 + row as u16)
    }
    /// Row-major cell list.
    fn cells(&self) -> Vec<Cell> {
        let mut v = Vec::with_capacity(self.rows() * self.cols());
        for r in self.r1..=self.r2 {
            for c in self.c1..=self.c2 {
                v.push((c, r))
            }
        }
        v
    }
    fn build(c1: i64, r1: i64, c2: i64, r2: i64) -> R<Rng> {
        let ok = |c: i64, r: i64| c >= 0 && c < COLS as i64 && r >= 0 && r < ROWS as i64;
        if !ok(c1, r1) || !ok(c2, r2) {
            return Err(Error::Ref);
        }
        Ok(Rng {
            c1: c1.min(c2) as u8,
            r1: r1.min(r2) as u16,
            c2: c1.max(c2) as u8,
            r2: r1.max(r2) as u16,
        })
    }
}

pub fn key((c, r): Cell) -> String {
    format!("{}{}", (b'A' + c) as char, r + 1)
}
fn col_letters(mut n: u64) -> String {
    let mut s = Vec::new();
    while n > 0 {
        n -= 1;
        s.push(b'A' + (n % 26) as u8);
        n /= 26;
    }
    s.reverse();
    String::from_utf8(s).unwrap()
}

/// `Some(Ok(cell))` for an A1-style reference inside the grid, `Some(Err)` for a well-formed
/// reference outside it, `None` when the text is not reference-shaped at all.
fn parse_cell(s: &str) -> Option<R<Cell>> {
    let s = s.trim();
    let b = s.as_bytes();
    let mut i = 0;
    if b.get(i) == Some(&b'$') {
        i += 1
    }
    let ls = i;
    while b.get(i).is_some_and(|x| x.is_ascii_alphabetic()) {
        i += 1
    }
    let le = i;
    if b.get(i) == Some(&b'$') {
        i += 1
    }
    let ds = i;
    while b.get(i).is_some_and(|x| x.is_ascii_digit()) {
        i += 1
    }
    if le == ls || ds == i || i != b.len() || le - ls > 3 {
        return None;
    }
    let mut col: u64 = 0;
    for x in &b[ls..le] {
        col = col * 26 + (x.to_ascii_uppercase() - b'A' + 1) as u64
    }
    let row: u64 = s[ds..].parse().ok()?;
    if col == 0 || col > COLS as u64 || row == 0 || row > ROWS as u64 {
        return Some(Err(Error::Ref));
    }
    Some(Ok(((col - 1) as u8, (row - 1) as u16)))
}
/// Text address for INDIRECT: `B3`, `$B$3`, `A1:C4`, `Blad1!A1`, or R1C1 when `a1` is false.
fn parse_address(text: &str, a1: bool) -> R<Rng> {
    let t = text.rsplit('!').next().unwrap_or("").trim();
    let one = |p: &str| -> R<Cell> {
        if a1 {
            return parse_cell(p).unwrap_or(Err(Error::Ref));
        }
        let u = p.trim().to_ascii_uppercase();
        let rest = u.strip_prefix('R').ok_or(Error::Ref)?;
        let (r, c) = rest.split_once('C').ok_or(Error::Ref)?;
        let (r, c): (i64, i64) = (r.parse().map_err(|_| Error::Ref)?, c.parse().map_err(|_| Error::Ref)?);
        Rng::build(c - 1, r - 1, c - 1, r - 1).map(|g| (g.c1, g.r1))
    };
    match t.split_once(':') {
        Some((a, b)) => {
            let (a, b) = (one(a)?, one(b)?);
            Rng::build(a.0 as i64, a.1 as i64, b.0 as i64, b.1 as i64)
        }
        None => one(t).map(Rng::one),
    }
}

/// Numeric text: digits with optional sign, decimal point, exponent and trailing `%`.
pub fn parse_number(s: &str) -> Option<f64> {
    let t = s.trim();
    let (t, pct) = match t.strip_suffix('%') {
        Some(x) => (x.trim_end(), true),
        None => (t, false),
    };
    if t.is_empty()
        || !t.bytes().all(|b| b.is_ascii_digit() || b"+-.eE".contains(&b))
        || !t.bytes().any(|b| b.is_ascii_digit())
    {
        return None;
    }
    let v: f64 = t.parse().ok()?;
    let v = if pct { v / 100. } else { v };
    v.is_finite().then_some(v)
}
/// A typed literal cell (no leading `=`).
pub fn literal(raw: &str) -> Val {
    if raw.trim().is_empty() {
        return Val::Empty;
    }
    if let Some(t) = raw.strip_prefix('\'') {
        return Val::Text(t.into());
    }
    if let Some(n) = parse_number(raw) {
        return Val::Num(n);
    }
    match raw.trim().to_uppercase().as_str() {
        "TRUE" | "WAAR" => Val::Bool(true),
        "FALSE" | "ONWAAR" => Val::Bool(false),
        _ => Val::Text(raw.into()),
    }
}

/// Up to 15 significant digits, no trailing zeros, like a spreadsheet's General format.
pub fn fmt_num(v: f64) -> String {
    if v == 0. {
        return "0".into();
    }
    if v == v.trunc() && v.abs() < 1e15 {
        return format!("{}", v as i64);
    }
    let mag = v.abs().log10().floor() as i32;
    if !(-9..=15).contains(&mag) {
        let s = format!("{:.14e}", v);
        let (m, e) = s.split_once('e').unwrap();
        let m = m.trim_end_matches('0').trim_end_matches('.');
        return format!("{m}E{e}");
    }
    let decimals = (14 - mag).clamp(0, 20) as usize;
    let s = format!("{:.*}", decimals, v);
    let s = if s.contains('.') { s.trim_end_matches('0').trim_end_matches('.').to_string() } else { s };
    if s == "-0" { "0".into() } else { s }
}

// ---------------------------------------------------------------- lexer / parser

#[derive(Clone, Debug, PartialEq)]
enum Tok {
    Num(f64),
    Str(String),
    Ident(String),
    Op(&'static str),
    LParen,
    RParen,
    Sep,
}
fn lex(s: &str) -> R<Vec<Tok>> {
    let c: Vec<char> = s.chars().collect();
    let mut i = 0;
    let mut out = Vec::new();
    while i < c.len() {
        let ch = c[i];
        if ch.is_whitespace() {
            i += 1;
            continue;
        }
        if ch.is_ascii_digit() || (ch == '.' && c.get(i + 1).is_some_and(|d| d.is_ascii_digit())) {
            let st = i;
            while i < c.len() && (c[i].is_ascii_digit() || c[i] == '.') {
                i += 1
            }
            if i < c.len() && (c[i] == 'e' || c[i] == 'E') {
                let mut j = i + 1;
                if j < c.len() && (c[j] == '+' || c[j] == '-') {
                    j += 1
                }
                if j < c.len() && c[j].is_ascii_digit() {
                    i = j;
                    while i < c.len() && c[i].is_ascii_digit() {
                        i += 1
                    }
                }
            }
            // A digit run followed by letters is not a number (e.g. `1A`).
            if i < c.len() && (c[i].is_alphabetic() || c[i] == '_') {
                return Err(Error::Parse);
            }
            let t: String = c[st..i].iter().collect();
            out.push(Tok::Num(t.parse().map_err(|_| Error::Parse)?));
            continue;
        }
        if ch == '"' {
            let mut t = String::new();
            i += 1;
            loop {
                match c.get(i) {
                    None => return Err(Error::Parse),
                    Some('"') if c.get(i + 1) == Some(&'"') => {
                        t.push('"');
                        i += 2
                    }
                    Some('"') => {
                        i += 1;
                        break;
                    }
                    Some(x) => {
                        t.push(*x);
                        i += 1
                    }
                }
            }
            out.push(Tok::Str(t));
            continue;
        }
        if ch.is_alphabetic() || ch == '_' || ch == '$' {
            let st = i;
            while i < c.len() && (c[i].is_alphanumeric() || c[i] == '_' || c[i] == '.' || c[i] == '$') {
                i += 1
            }
            out.push(Tok::Ident(c[st..i].iter().collect::<String>().to_uppercase()));
            continue;
        }
        let two: String = c[i..(i + 2).min(c.len())].iter().collect();
        let op = match two.as_str() {
            "<>" => Some("<>"),
            "<=" => Some("<="),
            ">=" => Some(">="),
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
            ',' | ';' => Tok::Sep,
            '+' => Tok::Op("+"),
            '-' => Tok::Op("-"),
            '*' => Tok::Op("*"),
            '/' => Tok::Op("/"),
            '^' => Tok::Op("^"),
            '&' => Tok::Op("&"),
            '%' => Tok::Op("%"),
            '=' => Tok::Op("="),
            '<' => Tok::Op("<"),
            '>' => Tok::Op(">"),
            ':' => Tok::Op(":"),
            _ => return Err(Error::Parse),
        });
        i += 1;
    }
    Ok(out)
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Op {
    Add,
    Sub,
    Mul,
    Div,
    Pow,
    Cat,
    Eq,
    Ne,
    Lt,
    Gt,
    Le,
    Ge,
}
#[derive(Clone, Debug, PartialEq)]
enum Node {
    Num(f64),
    Str(String),
    Bool(bool),
    Ref(R<Cell>),
    Name(String),
    Missing,
    Neg(Box<Node>),
    Pct(Box<Node>),
    Bin(Op, Box<Node>, Box<Node>),
    Range(Box<Node>, Box<Node>),
    Call(String, Vec<Node>),
}
struct Parser {
    t: Vec<Tok>,
    i: usize,
}
impl Parser {
    fn peek(&self) -> Option<&Tok> {
        self.t.get(self.i)
    }
    fn op(&mut self, ops: &[&'static str]) -> Option<&'static str> {
        if let Some(Tok::Op(o)) = self.peek() {
            if let Some(f) = ops.iter().find(|x| *x == o) {
                self.i += 1;
                return Some(f);
            }
        }
        None
    }
    fn compare(&mut self) -> R<Node> {
        let mut l = self.concat()?;
        while let Some(o) = self.op(&["=", "<>", "<", ">", "<=", ">="]) {
            let op = match o {
                "=" => Op::Eq,
                "<>" => Op::Ne,
                "<" => Op::Lt,
                ">" => Op::Gt,
                "<=" => Op::Le,
                _ => Op::Ge,
            };
            l = Node::Bin(op, Box::new(l), Box::new(self.concat()?));
        }
        Ok(l)
    }
    fn concat(&mut self) -> R<Node> {
        let mut l = self.add()?;
        while self.op(&["&"]).is_some() {
            l = Node::Bin(Op::Cat, Box::new(l), Box::new(self.add()?));
        }
        Ok(l)
    }
    fn add(&mut self) -> R<Node> {
        let mut l = self.mul()?;
        while let Some(o) = self.op(&["+", "-"]) {
            let op = if o == "+" { Op::Add } else { Op::Sub };
            l = Node::Bin(op, Box::new(l), Box::new(self.mul()?));
        }
        Ok(l)
    }
    fn mul(&mut self) -> R<Node> {
        let mut l = self.pow()?;
        while let Some(o) = self.op(&["*", "/"]) {
            let op = if o == "*" { Op::Mul } else { Op::Div };
            l = Node::Bin(op, Box::new(l), Box::new(self.pow()?));
        }
        Ok(l)
    }
    fn pow(&mut self) -> R<Node> {
        let mut l = self.unary()?;
        while self.op(&["^"]).is_some() {
            l = Node::Bin(Op::Pow, Box::new(l), Box::new(self.unary()?));
        }
        Ok(l)
    }
    /// Unary minus binds tighter than `^`, as in spreadsheets: -2^2 = 4.
    fn unary(&mut self) -> R<Node> {
        if let Some(o) = self.op(&["-", "+"]) {
            let v = self.unary()?;
            return Ok(if o == "-" { Node::Neg(Box::new(v)) } else { v });
        }
        let mut v = self.range()?;
        while self.op(&["%"]).is_some() {
            v = Node::Pct(Box::new(v));
        }
        Ok(v)
    }
    fn range(&mut self) -> R<Node> {
        let mut l = self.primary()?;
        while self.op(&[":"]).is_some() {
            l = Node::Range(Box::new(l), Box::new(self.primary()?));
        }
        Ok(l)
    }
    fn primary(&mut self) -> R<Node> {
        let t = self.peek().cloned().ok_or(Error::Parse)?;
        self.i += 1;
        match t {
            Tok::Num(n) => Ok(Node::Num(n)),
            Tok::Str(s) => Ok(Node::Str(s)),
            Tok::LParen => {
                let v = self.compare()?;
                if self.peek() != Some(&Tok::RParen) {
                    return Err(Error::Parse);
                }
                self.i += 1;
                Ok(v)
            }
            Tok::Ident(name) => {
                if self.peek() == Some(&Tok::LParen) {
                    self.i += 1;
                    let mut args = Vec::new();
                    if self.peek() == Some(&Tok::RParen) {
                        self.i += 1;
                        return Ok(Node::Call(name, args));
                    }
                    loop {
                        if matches!(self.peek(), Some(Tok::Sep) | Some(Tok::RParen)) {
                            args.push(Node::Missing)
                        } else {
                            args.push(self.compare()?)
                        }
                        match self.peek() {
                            Some(Tok::Sep) => self.i += 1,
                            Some(Tok::RParen) => {
                                self.i += 1;
                                return Ok(Node::Call(name, args));
                            }
                            _ => return Err(Error::Parse),
                        }
                    }
                }
                if let Some(r) = parse_cell(&name) {
                    return Ok(Node::Ref(r));
                }
                Ok(match name.as_str() {
                    "TRUE" | "WAAR" => Node::Bool(true),
                    "FALSE" | "ONWAAR" => Node::Bool(false),
                    _ => Node::Name(name),
                })
            }
            _ => Err(Error::Parse),
        }
    }
}
fn parse(src: &str) -> R<Node> {
    let mut p = Parser { t: lex(src)?, i: 0 };
    if p.t.is_empty() {
        return Err(Error::Parse);
    }
    let n = p.compare()?;
    if p.i != p.t.len() {
        return Err(Error::Parse);
    }
    Ok(n)
}

// ---------------------------------------------------------------- evaluation helpers

fn to_num(v: &Val) -> R<f64> {
    match v {
        Val::Num(n) => Ok(*n),
        Val::Bool(b) => Ok(*b as i32 as f64),
        Val::Empty => Ok(0.),
        Val::Text(s) => parse_number(s).ok_or(Error::Value),
        Val::Err(e) => Err(*e),
    }
}
fn to_text(v: &Val) -> R<String> {
    match v {
        Val::Err(e) => Err(*e),
        v => Ok(v.display()),
    }
}
fn to_bool(v: &Val) -> R<bool> {
    match v {
        Val::Bool(b) => Ok(*b),
        Val::Num(n) => Ok(*n != 0.),
        Val::Empty => Ok(false),
        Val::Text(s) => match s.trim().to_uppercase().as_str() {
            "TRUE" | "WAAR" => Ok(true),
            "FALSE" | "ONWAAR" => Ok(false),
            _ => Err(Error::Value),
        },
        Val::Err(e) => Err(*e),
    }
}
fn lower(s: &str) -> String {
    s.to_lowercase()
}
/// Spreadsheet ordering: numbers < text < booleans; text compares case-insensitively.
/// An empty value takes the type of the other side (0, "" or FALSE).
fn compare(a: &Val, b: &Val) -> Ordering {
    let fill = |x: &Val, other: &Val| match (x, other) {
        (Val::Empty, Val::Text(_)) => Val::Text(String::new()),
        (Val::Empty, Val::Bool(_)) => Val::Bool(false),
        (Val::Empty, _) => Val::Num(0.),
        (x, _) => x.clone(),
    };
    let (a, b) = (fill(a, b), fill(b, a));
    let rank = |v: &Val| match v {
        Val::Num(_) => 0,
        Val::Text(_) => 1,
        _ => 2,
    };
    match (&a, &b) {
        (Val::Num(x), Val::Num(y)) => x.partial_cmp(y).unwrap_or(Ordering::Equal),
        (Val::Text(x), Val::Text(y)) => lower(x).cmp(&lower(y)),
        (Val::Bool(x), Val::Bool(y)) => x.cmp(y),
        _ => rank(&a).cmp(&rank(&b)),
    }
}
/// Wildcard match: `*` any run, `?` one char, `~` escapes. Case-insensitive.
fn wildcard(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = lower(pattern).chars().collect();
    let t: Vec<char> = lower(text).chars().collect();
    fn go(p: &[char], t: &[char]) -> bool {
        match p.first() {
            None => t.is_empty(),
            Some('*') => (0..=t.len()).any(|k| go(&p[1..], &t[k..])),
            Some('?') => !t.is_empty() && go(&p[1..], &t[1..]),
            Some('~') if p.len() > 1 => t.first() == Some(&p[1]) && go(&p[2..], &t[1..]),
            Some(c) => t.first() == Some(c) && go(&p[1..], &t[1..]),
        }
    }
    go(&p, &t)
}
fn has_wild(s: &str) -> bool {
    s.contains('*') || s.contains('?')
}
/// Exact lookup equality (MATCH 0, VLOOKUP FALSE): same type, text case-insensitive with wildcards.
fn lookup_eq(needle: &Val, cell: &Val) -> bool {
    match (needle, cell) {
        (Val::Text(p), Val::Text(t)) => {
            if has_wild(p) {
                wildcard(p, t)
            } else {
                lower(p) == lower(t)
            }
        }
        (Val::Num(a), Val::Num(b)) => a == b,
        (Val::Bool(a), Val::Bool(b)) => a == b,
        _ => false,
    }
}
fn same_kind(a: &Val, b: &Val) -> bool {
    std::mem::discriminant(a) == std::mem::discriminant(b)
}

struct Crit {
    op: Op,
    val: Val,
}
fn criterion(v: Val) -> Crit {
    let s = match v {
        Val::Text(s) => s,
        Val::Empty => return Crit { op: Op::Eq, val: Val::Text(String::new()) },
        v => return Crit { op: Op::Eq, val: v },
    };
    let (op, rest) = [(">=", Op::Ge), ("<=", Op::Le), ("<>", Op::Ne), (">", Op::Gt), ("<", Op::Lt), ("=", Op::Eq)]
        .iter()
        .find_map(|(p, o)| s.strip_prefix(*p).map(|r| (*o, r)))
        .unwrap_or((Op::Eq, s.as_str()));
    let val = if let Some(n) = parse_number(rest) {
        Val::Num(n)
    } else {
        match rest.to_uppercase().as_str() {
            "TRUE" | "WAAR" => Val::Bool(true),
            "FALSE" | "ONWAAR" => Val::Bool(false),
            _ => Val::Text(rest.into()),
        }
    };
    Crit { op, val }
}
fn order_ok(op: Op, o: Ordering) -> bool {
    match op {
        Op::Eq => o == Ordering::Equal,
        Op::Ne => o != Ordering::Equal,
        Op::Lt => o == Ordering::Less,
        Op::Gt => o == Ordering::Greater,
        Op::Le => o != Ordering::Greater,
        _ => o != Ordering::Less,
    }
}
fn matches(c: &Crit, cell: &Val) -> bool {
    let blank = matches!(cell, Val::Empty) || matches!(cell, Val::Text(s) if s.is_empty());
    match &c.val {
        Val::Num(n) => {
            let x = match cell {
                Val::Num(x) => Some(*x),
                Val::Text(s) => parse_number(s),
                _ => None,
            };
            match x {
                Some(x) => order_ok(c.op, x.partial_cmp(n).unwrap_or(Ordering::Equal)),
                None => c.op == Op::Ne,
            }
        }
        Val::Bool(b) => match cell {
            Val::Bool(x) => order_ok(c.op, x.cmp(b)),
            _ => c.op == Op::Ne,
        },
        Val::Text(t) if t.is_empty() => match c.op {
            Op::Eq => blank,
            Op::Ne => !blank,
            _ => false,
        },
        Val::Text(t) => match (c.op, cell) {
            (Op::Eq, Val::Text(s)) => wildcard(t, s),
            (Op::Eq, _) => false,
            (Op::Ne, Val::Text(s)) => !wildcard(t, s),
            (Op::Ne, _) => true,
            (op, Val::Text(s)) => order_ok(op, lower(s).cmp(&lower(t))),
            _ => false,
        },
        _ => false,
    }
}

/// Excel serial date: days since 1899-12-30.
fn epoch() -> NaiveDate {
    NaiveDate::from_ymd_opt(1899, 12, 30).unwrap()
}
fn serial_date(n: f64) -> R<chrono::NaiveDateTime> {
    if !(0. ..2_958_466.).contains(&n) {
        return Err(Error::Num);
    }
    let days = n.floor();
    let secs = ((n - days) * 86400.).round() as i64;
    Ok(epoch().and_hms_opt(0, 0, 0).unwrap() + Duration::days(days as i64) + Duration::seconds(secs))
}
fn date_serial(d: NaiveDate) -> f64 {
    (d - epoch()).num_days() as f64
}

/// TEXT(value; format): number codes (`0`, `0.00`, `#,##0.00`, `0%`, literal prefix/suffix)
/// and date codes (`d dd m mm mmm mmmm yy yyyy h hh mm ss`).
fn text_format(v: f64, fmt: &str) -> R<String> {
    let f = fmt.split(';').next().unwrap_or("");
    let up = f.to_ascii_lowercase();
    if f.is_empty() || up == "general" || up == "standaard" {
        return Ok(fmt_num(v));
    }
    if !f.contains(['0', '#']) && up.contains(['d', 'm', 'y', 'j', 'h', 's']) {
        let dt = serial_date(v)?;
        let ch: Vec<char> = f.chars().collect();
        let mut out = String::new();
        let mut i = 0;
        let mut after_hour = false;
        const MONTHS: [&str; 12] = ["januari", "februari", "maart", "april", "mei", "juni", "juli", "augustus", "september", "oktober", "november", "december"];
        while i < ch.len() {
            let c = ch[i].to_ascii_lowercase();
            if !"dmyjhs".contains(c) {
                if ch[i] != '"' && ch[i] != '\\' {
                    out.push(ch[i])
                }
                i += 1;
                continue;
            }
            let mut n = 0;
            while i < ch.len() && ch[i].to_ascii_lowercase() == c {
                n += 1;
                i += 1
            }
            let minute = c == 'm' && (after_hour || ch[i..].iter().find(|x| x.is_alphabetic()).is_some_and(|x| x.to_ascii_lowercase() == 's'));
            match c {
                'd' => out += &if n >= 2 { format!("{:02}", dt.day()) } else { dt.day().to_string() },
                'y' | 'j' => out += &if n <= 2 { format!("{:02}", dt.year() % 100) } else { dt.year().to_string() },
                'h' => {
                    after_hour = true;
                    out += &if n >= 2 { format!("{:02}", dt.hour()) } else { dt.hour().to_string() }
                }
                's' => out += &format!("{:02}", dt.second()),
                _ if minute => {
                    after_hour = false;
                    out += &if n >= 2 { format!("{:02}", dt.minute()) } else { dt.minute().to_string() }
                }
                _ => {
                    let m = dt.month() as usize;
                    out += &match n {
                        1 => m.to_string(),
                        2 => format!("{:02}", m),
                        3 => MONTHS[m - 1][..3].to_string(),
                        _ => MONTHS[m - 1].to_string(),
                    }
                }
            }
        }
        return Ok(out);
    }
    let ch: Vec<char> = f.chars().collect();
    let start = ch.iter().position(|c| "0#".contains(*c)).ok_or(Error::Value)?;
    let end = ch.iter().rposition(|c| "0#".contains(*c)).unwrap() + 1;
    let pattern: String = ch[start..end].iter().collect();
    let clean = |s: &[char]| s.iter().filter(|c| **c != '"' && **c != '\\').collect::<String>();
    let (prefix, suffix) = (clean(&ch[..start]), clean(&ch[end..]));
    let v = if f.contains('%') { v * 100. } else { v };
    let (int_pat, dec_pat) = pattern.split_once('.').unwrap_or((&pattern, ""));
    let group = int_pat.contains(',');
    let min_int = int_pat.chars().filter(|c| *c == '0').count();
    let min_dec = dec_pat.chars().filter(|c| *c == '0').count();
    let max_dec = dec_pat.chars().filter(|c| *c == '0' || *c == '#').count();
    let factor = 10f64.powi(max_dec as i32);
    let rounded = half_up(v.abs() * factor) / factor;
    let s = format!("{:.*}", max_dec, rounded);
    let (ip, dp) = s.split_once('.').unwrap_or((&s, ""));
    let mut ip = ip.trim_start_matches('0').to_string();
    while ip.len() < min_int {
        ip.insert(0, '0')
    }
    if group {
        let b: Vec<char> = ip.chars().collect();
        ip = b
            .iter()
            .enumerate()
            .flat_map(|(k, c)| {
                let sep = k > 0 && (b.len() - k) % 3 == 0;
                if sep { vec![',', *c] } else { vec![*c] }
            })
            .collect();
    }
    let mut dp = dp.to_string();
    while dp.len() > min_dec && dp.ends_with('0') {
        dp.pop();
    }
    let sign = if v < 0. && rounded != 0. { "-" } else { "" };
    let num = if dp.is_empty() { ip } else { format!("{ip}.{dp}") };
    Ok(format!("{sign}{prefix}{num}{suffix}"))
}
/// Removes binary noise before rounding, so 2.675*100 = 267.4999… counts as 267.5.
fn denoise(y: f64) -> f64 {
    format!("{:.9}", y).parse().unwrap_or(y)
}
/// Half away from zero.
fn half_up(y: f64) -> f64 {
    denoise(y).round()
}
/// mode 0 ROUND, 1 ROUNDUP (away from zero), 2 ROUNDDOWN (toward zero).
fn round_to(x: f64, digits: f64, mode: i8) -> f64 {
    let d = digits.trunc() as i32;
    let p = 10f64.powi(d.abs());
    let y = denoise(if d >= 0 { x * p } else { x / p });
    let r = match mode {
        0 => y.round(),
        1 => y.signum() * y.abs().ceil(),
        _ => y.trunc(),
    };
    if d >= 0 { r / p } else { r * p }
}

// ---------------------------------------------------------------- evaluator

enum Arg {
    V(Val),
    R(Rng),
}

pub struct Sheet<'a> {
    cells: &'a Json,
    cache: HashMap<Cell, Val>,
    stack: Vec<Cell>,
    cyclic: HashSet<Cell>,
    today: NaiveDate,
    now: f64,
}
impl<'a> Sheet<'a> {
    pub fn new(cells: &'a Json) -> Self {
        let now = chrono::Local::now().naive_local();
        let today = now.date();
        let frac = now.time().num_seconds_from_midnight() as f64 / 86400.;
        Sheet { cells, cache: HashMap::new(), stack: Vec::new(), cyclic: HashSet::new(), today, now: date_serial(today) + frac }
    }
    #[cfg(test)]
    fn with_today(cells: &'a Json, today: NaiveDate) -> Self {
        let mut s = Sheet::new(cells);
        s.today = today;
        s.now = date_serial(today);
        s
    }
    /// Value of a cell by key (`A1`); keys outside the grid give #BEREIK.
    pub fn value_of(&mut self, k: &str) -> Val {
        match parse_cell(k) {
            Some(Ok(c)) => self.cell(c),
            _ => Val::Err(Error::Ref),
        }
    }
    fn cell(&mut self, c: Cell) -> Val {
        if let Some(v) = self.cache.get(&c) {
            return v.clone();
        }
        if let Some(pos) = self.stack.iter().position(|x| *x == c) {
            self.cyclic.extend(self.stack[pos..].iter().copied());
            return Val::Err(Error::Cycle);
        }
        let cells = self.cells;
        let raw = cells[key(c)].as_str().unwrap_or("");
        let v = if let Some(src) = raw.strip_prefix('=') {
            self.stack.push(c);
            let v = match parse(src) {
                Ok(n) => {
                    let a = self.eval(&n);
                    self.deref(a)
                }
                Err(e) => Val::Err(e),
            };
            self.stack.pop();
            let v = match v {
                _ if self.cyclic.contains(&c) => Val::Err(Error::Cycle),
                Val::Empty => Val::Num(0.),
                Val::Num(n) if !n.is_finite() => Val::Err(Error::Num),
                v => v,
            };
            if v == Val::Err(Error::Cycle) {
                self.cyclic.insert(c);
            }
            v
        } else {
            literal(raw)
        };
        self.cache.insert(c, v.clone());
        v
    }
    fn deref(&mut self, a: Arg) -> Val {
        match a {
            Arg::V(v) => v,
            Arg::R(r) if r.rows() == 1 && r.cols() == 1 => self.cell((r.c1, r.r1)),
            Arg::R(_) => Val::Err(Error::Value),
        }
    }
    fn value(&mut self, n: &Node) -> Val {
        let a = self.eval(n);
        self.deref(a)
    }
    fn v(&mut self, n: &Node) -> R<Val> {
        match self.value(n) {
            Val::Err(e) => Err(e),
            v => Ok(v),
        }
    }
    fn num(&mut self, n: &Node) -> R<f64> {
        to_num(&self.value(n))
    }
    fn int(&mut self, n: &Node) -> R<i64> {
        let x = self.num(n)?;
        if x.abs() > 1e12 {
            return Err(Error::Num);
        }
        Ok(x.trunc() as i64)
    }
    fn text(&mut self, n: &Node) -> R<String> {
        to_text(&self.value(n))
    }
    fn boolean(&mut self, n: &Node) -> R<bool> {
        to_bool(&self.value(n))
    }
    fn reference(&mut self, n: &Node) -> R<Rng> {
        match self.eval(n) {
            Arg::R(r) => Ok(r),
            Arg::V(Val::Err(e)) => Err(e),
            Arg::V(_) => Err(Error::Value),
        }
    }
    /// Values of a range or a single argument; `true` marks values that came from cells.
    fn flatten(&mut self, args: &[Node]) -> Vec<(Val, bool)> {
        let mut out = Vec::new();
        for a in args {
            if *a == Node::Missing {
                continue;
            }
            match self.eval(a) {
                Arg::R(r) => {
                    for c in r.cells() {
                        out.push((self.cell(c), true))
                    }
                }
                Arg::V(v) => out.push((v, false)),
            }
        }
        out
    }
    /// Numbers for SUM-like functions: cells contribute numbers only; direct arguments are coerced.
    fn numbers(&mut self, args: &[Node]) -> R<Vec<f64>> {
        let mut out = Vec::new();
        for (v, from_ref) in self.flatten(args) {
            match (v, from_ref) {
                (Val::Err(e), _) => return Err(e),
                (Val::Num(n), _) => out.push(n),
                (_, true) => {}
                (v, false) => out.push(to_num(&v)?),
            }
        }
        Ok(out)
    }
    fn eval(&mut self, n: &Node) -> Arg {
        match self.eval_r(n) {
            Ok(a) => a,
            Err(e) => Arg::V(Val::Err(e)),
        }
    }
    fn eval_r(&mut self, n: &Node) -> R<Arg> {
        Ok(match n {
            Node::Num(x) => Arg::V(Val::Num(*x)),
            Node::Str(s) => Arg::V(Val::Text(s.clone())),
            Node::Bool(b) => Arg::V(Val::Bool(*b)),
            Node::Missing => Arg::V(Val::Empty),
            Node::Name(_) => return Err(Error::Name),
            Node::Ref(r) => Arg::R(Rng::one((*r)?)),
            Node::Range(a, b) => {
                let (a, b) = (self.reference(a)?, self.reference(b)?);
                Arg::R(Rng::build(
                    a.c1.min(b.c1) as i64,
                    a.r1.min(b.r1) as i64,
                    a.c2.max(b.c2) as i64,
                    a.r2.max(b.r2) as i64,
                )?)
            }
            Node::Neg(x) => Arg::V(Val::Num(-self.num(x)?)),
            Node::Pct(x) => Arg::V(Val::Num(self.num(x)? / 100.)),
            Node::Bin(op, a, b) => {
                let (a, b) = (self.v(a)?, self.v(b)?);
                Arg::V(binary(*op, &a, &b)?)
            }
            Node::Call(name, args) => self.call(name, args)?,
        })
    }
    fn current(&self) -> R<Cell> {
        self.stack.last().copied().ok_or(Error::Value)
    }
    fn call(&mut self, name: &str, a: &[Node]) -> R<Arg> {
        let arity = |min: usize, max: usize| if a.len() < min || a.len() > max { Err(Error::Parse) } else { Ok(()) };
        let opt = |i: usize| a.get(i).filter(|n| **n != Node::Missing);
        let v = |x: Val| Ok(Arg::V(x));
        let name = name.strip_prefix("_XLFN.").unwrap_or(name);
        match name {
            "SUM" | "SOM" => v(Val::Num(self.numbers(a)?.iter().sum())),
            "PRODUCT" => v(Val::Num(self.numbers(a)?.iter().product())),
            "AVERAGE" | "GEMIDDELDE" => {
                let n = self.numbers(a)?;
                if n.is_empty() {
                    return Err(DIV0);
                }
                v(Val::Num(n.iter().sum::<f64>() / n.len() as f64))
            }
            "MIN" | "MAX" => {
                let n = self.numbers(a)?;
                let r = if name == "MIN" { n.iter().cloned().fold(f64::INFINITY, f64::min) } else { n.iter().cloned().fold(f64::NEG_INFINITY, f64::max) };
                v(Val::Num(if n.is_empty() { 0. } else { r }))
            }
            "COUNT" | "AANTAL" => {
                let c = self.flatten(a).iter().filter(|(x, r)| matches!(x, Val::Num(_)) || (!r && matches!(x, Val::Text(s) if parse_number(s).is_some()) || (!r && matches!(x, Val::Bool(_))))).count();
                v(Val::Num(c as f64))
            }
            "COUNTA" => v(Val::Num(self.flatten(a).iter().filter(|(x, _)| *x != Val::Empty).count() as f64)),
            "COUNTBLANK" => {
                arity(1, 1)?;
                let r = self.reference(&a[0])?;
                let c = r.cells().into_iter().filter(|c| matches!(self.cell(*c), Val::Empty) || self.cell(*c) == Val::Text(String::new())).count();
                v(Val::Num(c as f64))
            }
            "COUNTIF" | "SUMIF" | "AVERAGEIF" => {
                arity(2, if name == "COUNTIF" { 2 } else { 3 })?;
                let r = self.reference(&a[0])?;
                let crit = criterion(self.v(&a[1])?);
                let target = match opt(2) {
                    Some(n) => {
                        let s = self.reference(n)?;
                        Some(Rng::build(s.c1 as i64, s.r1 as i64, s.c1 as i64 + r.cols() as i64 - 1, s.r1 as i64 + r.rows() as i64 - 1)?)
                    }
                    None => None,
                };
                let (mut count, mut total) = (0usize, 0.);
                for row in 0..r.rows() {
                    for col in 0..r.cols() {
                        if !matches(&crit, &self.cell(r.at(row, col))) {
                            continue;
                        }
                        count += 1;
                        if name != "COUNTIF" {
                            match self.cell(target.unwrap_or(r).at(row, col)) {
                                Val::Num(n) => total += n,
                                Val::Err(e) => return Err(e),
                                _ => {}
                            }
                        }
                    }
                }
                match name {
                    "COUNTIF" => v(Val::Num(count as f64)),
                    "SUMIF" => v(Val::Num(total)),
                    _ if count == 0 => Err(DIV0),
                    _ => v(Val::Num(total / count as f64)),
                }
            }
            "IF" | "ALS" => {
                arity(1, 3)?;
                if self.boolean(&a[0])? {
                    Ok(a.get(1).map(|n| self.eval(n)).unwrap_or(Arg::V(Val::Bool(true))))
                } else {
                    Ok(a.get(2).map(|n| self.eval(n)).unwrap_or(Arg::V(Val::Bool(false))))
                }
            }
            "IFS" => {
                if a.is_empty() || a.len() % 2 != 0 {
                    return Err(Error::Parse);
                }
                for p in a.chunks(2) {
                    if self.boolean(&p[0])? {
                        return Ok(self.eval(&p[1]));
                    }
                }
                Err(Error::NA)
            }
            "IFERROR" | "IFNA" => {
                arity(2, 2)?;
                let x = self.eval(&a[0]);
                let val = self.deref(x);
                match val {
                    Val::Err(e) if name == "IFERROR" || e == Error::NA => Ok(self.eval(&a[1])),
                    val => v(val),
                }
            }
            "CHOOSE" => {
                if a.len() < 2 {
                    return Err(Error::Parse);
                }
                let i = self.int(&a[0])?;
                if i < 1 || i as usize >= a.len() {
                    return Err(Error::Value);
                }
                Ok(self.eval(&a[i as usize]))
            }
            "AND" | "OR" | "XOR" => {
                let mut bools = Vec::new();
                for (x, from_ref) in self.flatten(a) {
                    match (x, from_ref) {
                        (Val::Err(e), _) => return Err(e),
                        (Val::Bool(b), _) => bools.push(b),
                        (Val::Num(n), _) => bools.push(n != 0.),
                        (_, true) => {}
                        (x, false) => bools.push(to_bool(&x)?),
                    }
                }
                if bools.is_empty() {
                    return Err(Error::Value);
                }
                v(Val::Bool(match name {
                    "AND" => bools.iter().all(|b| *b),
                    "OR" => bools.iter().any(|b| *b),
                    _ => bools.iter().filter(|b| **b).count() % 2 == 1,
                }))
            }
            "NOT" => {
                arity(1, 1)?;
                v(Val::Bool(!self.boolean(&a[0])?))
            }
            "TRUE" | "FALSE" => {
                arity(0, 0)?;
                v(Val::Bool(name == "TRUE"))
            }
            "ISBLANK" | "ISNUMBER" | "ISTEXT" | "ISERROR" | "ISERR" | "ISNA" | "ISLOGICAL" | "ISNONTEXT" => {
                arity(1, 1)?;
                let x = self.value(&a[0]);
                v(Val::Bool(match name {
                    "ISBLANK" => x == Val::Empty,
                    "ISNUMBER" => matches!(x, Val::Num(_)),
                    "ISTEXT" => matches!(x, Val::Text(_)),
                    "ISNONTEXT" => !matches!(x, Val::Text(_)),
                    "ISLOGICAL" => matches!(x, Val::Bool(_)),
                    "ISNA" => x == Val::Err(Error::NA),
                    "ISERR" => matches!(x, Val::Err(e) if e != Error::NA),
                    _ => matches!(x, Val::Err(_)),
                }))
            }
            "INDIRECT" => {
                arity(1, 2)?;
                let t = self.text(&a[0])?;
                let a1 = match opt(1) {
                    Some(n) => self.boolean(n)?,
                    None => true,
                };
                Ok(Arg::R(parse_address(&t, a1)?))
            }
            "ADDRESS" => {
                arity(2, 5)?;
                let (r, c) = (self.int(&a[0])?, self.int(&a[1])?);
                let abs = match opt(2) {
                    Some(n) => self.int(n)?,
                    None => 1,
                };
                let a1 = match opt(3) {
                    Some(n) => self.boolean(n)?,
                    None => true,
                };
                if r < 1 || c < 1 || !(1..=4).contains(&abs) || r > 1_048_576 || c > 16_384 {
                    return Err(Error::Value);
                }
                let (ar, ac) = (abs == 1 || abs == 2, abs == 1 || abs == 3);
                let mut s = if a1 {
                    format!("{}{}{}{}", if ac { "$" } else { "" }, col_letters(c as u64), if ar { "$" } else { "" }, r)
                } else {
                    format!("R{}C{}", if ar { r.to_string() } else { format!("[{r}]") }, if ac { c.to_string() } else { format!("[{c}]") })
                };
                if let Some(n) = opt(4) {
                    let sheet = self.text(n)?;
                    let quote = sheet.contains(|ch: char| !ch.is_alphanumeric() && ch != '_');
                    s = if quote { format!("'{sheet}'!{s}") } else { format!("{sheet}!{s}") };
                }
                v(Val::Text(s))
            }
            "INDEX" => {
                arity(2, 3)?;
                let r = self.reference(&a[0])?;
                let mut row = self.int(&a[1])?;
                let mut col = match opt(2) {
                    Some(n) => self.int(n)?,
                    None => 0,
                };
                if opt(2).is_none() {
                    if r.rows() == 1 && r.cols() > 1 {
                        col = row;
                        row = 0;
                    } else if r.cols() == 1 {
                        col = 1;
                    }
                }
                if row < 0 || col < 0 || row as usize > r.rows() || col as usize > r.cols() {
                    return Err(Error::Ref);
                }
                let (r1, r2) = if row == 0 { (r.r1 as i64, r.r2 as i64) } else { (r.r1 as i64 + row - 1, r.r1 as i64 + row - 1) };
                let (c1, c2) = if col == 0 { (r.c1 as i64, r.c2 as i64) } else { (r.c1 as i64 + col - 1, r.c1 as i64 + col - 1) };
                Ok(Arg::R(Rng::build(c1, r1, c2, r2)?))
            }
            "MATCH" => {
                arity(2, 3)?;
                let needle = self.v(&a[0])?;
                let r = self.reference(&a[1])?;
                let kind = match opt(2) {
                    Some(n) => self.int(n)?,
                    None => 1,
                };
                if r.rows() != 1 && r.cols() != 1 {
                    return Err(Error::NA);
                }
                let items: Vec<Val> = r.cells().into_iter().map(|c| self.cell(c)).collect();
                let found = lookup(&needle, &items, kind)?;
                v(Val::Num((found + 1) as f64))
            }
            "VLOOKUP" | "HLOOKUP" => {
                arity(3, 4)?;
                let needle = self.v(&a[0])?;
                let r = self.reference(&a[1])?;
                let idx = self.int(&a[2])?;
                let approx = match opt(3) {
                    Some(n) => self.boolean(n)?,
                    None => true,
                };
                let vertical = name == "VLOOKUP";
                let (lines, width) = if vertical { (r.rows(), r.cols()) } else { (r.cols(), r.rows()) };
                if idx < 1 {
                    return Err(Error::Value);
                }
                if idx as usize > width {
                    return Err(Error::Ref);
                }
                let at = |line: usize, k: usize| if vertical { r.at(line, k) } else { r.at(k, line) };
                let keys: Vec<Val> = (0..lines).map(|l| self.cell(at(l, 0))).collect();
                let found = lookup(&needle, &keys, if approx { 1 } else { 0 })?;
                v(self.cell(at(found, idx as usize - 1)))
            }
            "OFFSET" => {
                arity(3, 5)?;
                let base = self.reference(&a[0])?;
                let (dr, dc) = (self.int(&a[1])?, self.int(&a[2])?);
                let h = match opt(3) {
                    Some(n) => self.int(n)?,
                    None => base.rows() as i64,
                };
                let w = match opt(4) {
                    Some(n) => self.int(n)?,
                    None => base.cols() as i64,
                };
                if h < 1 || w < 1 {
                    return Err(Error::Ref);
                }
                let (r1, c1) = (base.r1 as i64 + dr, base.c1 as i64 + dc);
                Ok(Arg::R(Rng::build(c1, r1, c1 + w - 1, r1 + h - 1)?))
            }
            "ROW" | "COLUMN" | "ROWS" | "COLUMNS" => {
                let r = match opt(0) {
                    Some(n) => self.reference(n)?,
                    None if name.ends_with('S') => return Err(Error::Parse),
                    None => Rng::one(self.current()?),
                };
                v(Val::Num(match name {
                    "ROW" => r.r1 as f64 + 1.,
                    "COLUMN" => r.c1 as f64 + 1.,
                    "ROWS" => r.rows() as f64,
                    _ => r.cols() as f64,
                }))
            }
            "LEN" => {
                arity(1, 1)?;
                v(Val::Num(self.text(&a[0])?.chars().count() as f64))
            }
            "LEFT" | "RIGHT" => {
                arity(1, 2)?;
                let t: Vec<char> = self.text(&a[0])?.chars().collect();
                let n = match opt(1) {
                    Some(x) => self.int(x)?,
                    None => 1,
                };
                if n < 0 {
                    return Err(Error::Value);
                }
                let n = (n as usize).min(t.len());
                let s = if name == "LEFT" { &t[..n] } else { &t[t.len() - n..] };
                v(Val::Text(s.iter().collect()))
            }
            "MID" => {
                arity(3, 3)?;
                let t: Vec<char> = self.text(&a[0])?.chars().collect();
                let (st, n) = (self.int(&a[1])?, self.int(&a[2])?);
                if st < 1 || n < 0 {
                    return Err(Error::Value);
                }
                let st = (st as usize - 1).min(t.len());
                let en = (st + n as usize).min(t.len());
                v(Val::Text(t[st..en].iter().collect()))
            }
            "UPPER" | "LOWER" | "TRIM" | "PROPER" => {
                arity(1, 1)?;
                let t = self.text(&a[0])?;
                v(Val::Text(match name {
                    "UPPER" => t.to_uppercase(),
                    "LOWER" => t.to_lowercase(),
                    "TRIM" => t.split(' ').filter(|p| !p.is_empty()).collect::<Vec<_>>().join(" "),
                    _ => {
                        let mut prev = false;
                        t.chars()
                            .map(|c| {
                                let r = if prev { c.to_lowercase().collect::<String>() } else { c.to_uppercase().collect() };
                                prev = c.is_alphabetic();
                                r
                            })
                            .collect()
                    }
                }))
            }
            "CONCAT" | "CONCATENATE" => {
                let mut s = String::new();
                for (x, _) in self.flatten(a) {
                    s += &to_text(&x)?
                }
                v(Val::Text(s))
            }
            "TEXT" => {
                arity(2, 2)?;
                let x = self.v(&a[0])?;
                let f = self.text(&a[1])?;
                if matches!(&x, Val::Text(s) if parse_number(s).is_none()) {
                    return v(x);
                }
                let n = to_num(&x)?;
                v(Val::Text(text_format(n, &f)?))
            }
            "VALUE" => {
                arity(1, 1)?;
                match self.v(&a[0])? {
                    Val::Text(s) => v(Val::Num(parse_number(&s).ok_or(Error::Value)?)),
                    x => v(Val::Num(to_num(&x)?)),
                }
            }
            "EXACT" => {
                arity(2, 2)?;
                v(Val::Bool(self.text(&a[0])? == self.text(&a[1])?))
            }
            "ROUND" | "ROUNDUP" | "ROUNDDOWN" => {
                arity(1, 2)?;
                let x = self.num(&a[0])?;
                let d = match opt(1) {
                    Some(n) => self.num(n)?,
                    None => 0.,
                };
                v(Val::Num(round_to(x, d, match name {
                    "ROUND" => 0,
                    "ROUNDUP" => 1,
                    _ => 2,
                })))
            }
            "ABS" | "INT" | "SQRT" | "SIGN" => {
                arity(1, 1)?;
                let x = self.num(&a[0])?;
                v(Val::Num(match name {
                    "ABS" => x.abs(),
                    "INT" => x.floor(),
                    "SIGN" => if x == 0. { 0. } else { x.signum() },
                    _ if x < 0. => return Err(Error::Num),
                    _ => x.sqrt(),
                }))
            }
            "MOD" => {
                arity(2, 2)?;
                let (x, d) = (self.num(&a[0])?, self.num(&a[1])?);
                if d == 0. {
                    return Err(DIV0);
                }
                v(Val::Num(x - d * (x / d).floor()))
            }
            "POWER" => {
                arity(2, 2)?;
                let (x, y) = (self.num(&a[0])?, self.num(&a[1])?);
                v(binary(Op::Pow, &Val::Num(x), &Val::Num(y))?)
            }
            "TODAY" | "NOW" => {
                arity(0, 0)?;
                v(Val::Num(if name == "TODAY" { date_serial(self.today) } else { self.now }))
            }
            "DATE" => {
                arity(3, 3)?;
                let (y, m, d) = (self.int(&a[0])?, self.int(&a[1])?, self.int(&a[2])?);
                let y = if (0..1900).contains(&y) { y + 1900 } else { y };
                let months = y * 12 + (m - 1);
                let first = NaiveDate::from_ymd_opt(months.div_euclid(12) as i32, months.rem_euclid(12) as u32 + 1, 1).ok_or(Error::Num)?;
                let s = date_serial(first) + (d - 1) as f64;
                if s < 0. {
                    return Err(Error::Num);
                }
                v(Val::Num(s))
            }
            "YEAR" | "MONTH" | "DAY" | "WEEKDAY" => {
                arity(1, 1)?;
                let d = serial_date(self.num(&a[0])?)?;
                v(Val::Num(match name {
                    "YEAR" => d.year() as f64,
                    "MONTH" => d.month() as f64,
                    "DAY" => d.day() as f64,
                    _ => d.weekday().num_days_from_sunday() as f64 + 1.,
                }))
            }
            _ => Err(Error::Name),
        }
    }
}
/// MATCH semantics: 0 exact (wildcards), 1 largest <= needle, -1 smallest >= needle.
fn lookup(needle: &Val, items: &[Val], kind: i64) -> R<usize> {
    if kind == 0 {
        return items.iter().position(|x| lookup_eq(needle, x)).ok_or(Error::NA);
    }
    let mut best: Option<usize> = None;
    for (i, x) in items.iter().enumerate() {
        if !same_kind(needle, x) {
            continue;
        }
        let o = compare(x, needle);
        if kind > 0 {
            if o == Ordering::Greater {
                break;
            }
            best = Some(i);
        } else {
            if o == Ordering::Less {
                break;
            }
            best = Some(i);
        }
    }
    best.ok_or(Error::NA)
}
fn binary(op: Op, a: &Val, b: &Val) -> R<Val> {
    let num = |x: f64| if x.is_finite() { Ok(Val::Num(x)) } else { Err(Error::Num) };
    Ok(match op {
        Op::Add => num(to_num(a)? + to_num(b)?)?,
        Op::Sub => num(to_num(a)? - to_num(b)?)?,
        Op::Mul => num(to_num(a)? * to_num(b)?)?,
        Op::Div => {
            let (x, y) = (to_num(a)?, to_num(b)?);
            if y == 0. {
                return Err(DIV0);
            }
            num(x / y)?
        }
        Op::Pow => {
            let (x, y) = (to_num(a)?, to_num(b)?);
            if x == 0. && y == 0. {
                return Err(Error::Num);
            }
            num(x.powf(y))?
        }
        Op::Cat => Val::Text(to_text(a)? + &to_text(b)?),
        _ => Val::Bool(order_ok(op, compare(a, b))),
    })
}

/// Evaluates every formula cell (`=`…). `typed` gives `{"v":display,"t":"n|s|b|e"}` per cell,
/// otherwise the display string. Runs on a large stack so long reference chains cannot overflow.
pub fn evaluate_all(cells: &Json, typed: bool) -> Map<String, Json> {
    std::thread::scope(|s| {
        std::thread::Builder::new()
            .stack_size(64 << 20)
            .spawn_scoped(s, || {
                let mut sheet = Sheet::new(cells);
                let mut out = Map::new();
                if let Some(map) = cells.as_object() {
                    for (k, raw) in map {
                        if !raw.as_str().is_some_and(|v| v.starts_with('=')) {
                            continue;
                        }
                        let v = sheet.value_of(k);
                        out.insert(k.clone(), if typed { json!({"v":v.display(),"t":v.kind()}) } else { json!(v.display()) });
                    }
                }
                out
            })
            .expect("formula thread")
            .join()
            .unwrap_or_default()
    })
}
/// Evaluates one cell on a large stack.
pub fn evaluate(cells: &Json, k: &str) -> Val {
    std::thread::scope(|s| {
        std::thread::Builder::new()
            .stack_size(64 << 20)
            .spawn_scoped(s, || Sheet::new(cells).value_of(k))
            .expect("formula thread")
            .join()
            .unwrap_or(Val::Err(Error::Value))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    fn sheet(cells: Json, k: &str) -> Val {
        Sheet::with_today(&cells, NaiveDate::from_ymd_opt(2026, 11, 5).unwrap()).value_of(k)
    }
    fn f(formula: &str) -> Val {
        sheet(json!({ "Z100": formula }), "Z100")
    }
    fn fc(cells: Json, formula: &str) -> Val {
        let mut c = cells;
        c["Z100"] = json!(formula);
        sheet(c, "Z100")
    }
    fn n(x: f64) -> Val {
        Val::Num(x)
    }
    fn t(s: &str) -> Val {
        Val::Text(s.into())
    }
    fn e(x: Error) -> Val {
        Val::Err(x)
    }
    fn data() -> Json {
        json!({"A1":"Naam","B1":"Aantal","C1":"Prijs",
               "A2":"appel","B2":"3","C2":"0.5",
               "A3":"Peer","B3":"5","C3":"0.75",
               "A4":"kiwi","B4":"","C4":"1.2",
               "A5":"banaan","B5":"7","C5":"x",
               "D1":"10","D2":"20","D3":"30","D4":"40",
               "E1":"TRUE","E2":"onwaar","E3":"'5"})
    }

    #[test]
    fn literals_and_types() {
        assert_eq!(literal("12"), n(12.));
        assert_eq!(literal(" -1.5e2 "), n(-150.));
        assert_eq!(literal("50%"), n(0.5));
        assert_eq!(literal("'12"), t("12"));
        assert_eq!(literal("TRUE"), Val::Bool(true));
        assert_eq!(literal("Waar"), Val::Bool(true));
        assert_eq!(literal("inf"), t("inf"));
        assert_eq!(literal("NaN"), t("NaN"));
        assert_eq!(literal(""), Val::Empty);
        assert_eq!(literal("hallo"), t("hallo"));
    }
    #[test]
    fn number_display() {
        assert_eq!(fmt_num(0.1 + 0.2), "0.3");
        assert_eq!(fmt_num(11.), "11");
        assert_eq!(fmt_num(-2.5), "-2.5");
        assert_eq!(fmt_num(1. / 3.), "0.333333333333333");
        assert_eq!(fmt_num(1e20), "1E20");
        assert_eq!(fmt_num(1.5e-12), "1.5E-12");
        assert_eq!(fmt_num(123456789012.5), "123456789012.5");
    }
    #[test]
    fn operators_and_precedence() {
        assert_eq!(f("=1+2*3"), n(7.));
        assert_eq!(f("=(1+2)*3"), n(9.));
        assert_eq!(f("=2^3^2"), n(64.));
        assert_eq!(f("=-2^2"), n(4.));
        assert_eq!(f("=2^-1"), n(0.5));
        assert_eq!(f("=50%"), n(0.5));
        assert_eq!(f("=200*10%"), n(20.));
        assert_eq!(f("=--3"), n(3.));
        assert_eq!(f("=+4"), n(4.));
        assert_eq!(f("=1/0"), e(Error::Num));
        assert_eq!(f("=0^0"), e(Error::Num));
        assert_eq!(f("=10^400"), e(Error::Num));
        assert_eq!(f("=\"a\"&\"b\"&1&TRUE"), t("ab1TRUE"));
        assert_eq!(f("=1+2&\"x\""), t("3x"));
        assert_eq!(f("=\"3\"+4"), n(7.));
        assert_eq!(f("=\"x\"+4"), e(Error::Value));
        assert_eq!(f("=TRUE+1"), n(2.));
        assert_eq!(f("=.5*2"), n(1.));
        assert_eq!(f("=1e3"), n(1000.));
        assert_eq!(f("=\"he said \"\"hi\"\"\""), t("he said \"hi\""));
    }
    #[test]
    fn comparisons() {
        assert_eq!(f("=1<2"), Val::Bool(true));
        assert_eq!(f("=2<=2"), Val::Bool(true));
        assert_eq!(f("=3<>3"), Val::Bool(false));
        assert_eq!(f("=\"abc\"=\"ABC\""), Val::Bool(true));
        assert_eq!(f("=\"abc\"<\"abd\""), Val::Bool(true));
        assert_eq!(f("=\"B\">\"a\""), Val::Bool(true));
        assert_eq!(f("=1<\"a\""), Val::Bool(true));
        assert_eq!(f("=\"z\"<TRUE"), Val::Bool(true));
        assert_eq!(f("=1+1=2"), Val::Bool(true));
        assert_eq!(fc(json!({}), "=A1=0"), Val::Bool(true));
        assert_eq!(fc(json!({}), "=A1=\"\""), Val::Bool(true));
        assert_eq!(f("=EXACT(\"abc\";\"ABC\")"), Val::Bool(false));
        assert_eq!(f("=EXACT(\"abc\",\"abc\")"), Val::Bool(true));
    }
    #[test]
    fn parse_errors_and_names() {
        assert_eq!(f("=1+"), e(Error::Parse));
        assert_eq!(f("=(1"), e(Error::Parse));
        assert_eq!(f("=1)"), e(Error::Parse));
        assert_eq!(f("=\"open"), e(Error::Parse));
        assert_eq!(f("="), e(Error::Parse));
        assert_eq!(f("=1 2"), e(Error::Parse));
        assert_eq!(f("=FOO(1)"), e(Error::Name));
        assert_eq!(f("=foo"), e(Error::Name));
        assert_eq!(f("=AA1"), e(Error::Ref));
        assert_eq!(f("=A101"), e(Error::Ref));
        assert_eq!(f("=A0"), e(Error::Ref));
        assert_eq!(f("=SUM(A1:A200)"), e(Error::Ref));
        assert_eq!(f("=NOT()"), e(Error::Parse));
        assert_eq!(f("=1#"), e(Error::Parse));
    }
    #[test]
    fn references_ranges_and_case() {
        let d = data();
        assert_eq!(fc(d.clone(), "=b2+b3"), n(8.));
        assert_eq!(fc(d.clone(), "=$B$2*$C2"), n(1.5));
        assert_eq!(fc(d.clone(), "=sum(B2:B5)"), n(15.));
        assert_eq!(fc(d.clone(), "=SUM(B5:B2)"), n(15.));
        assert_eq!(fc(d.clone(), "=SUM(B2:C3)"), n(9.25));
        assert_eq!(fc(d.clone(), "=SUM(B2:B3)*2+SUM(D1:D2)"), n(46.));
        assert_eq!(fc(d.clone(), "=B4"), n(0.));
        assert_eq!(fc(d.clone(), "=A2"), t("appel"));
        assert_eq!(fc(d.clone(), "=A2*2"), e(Error::Value));
        assert_eq!(fc(d.clone(), "=B2:B3"), e(Error::Value));
        assert_eq!(fc(d.clone(), "=E1"), Val::Bool(true));
        assert_eq!(fc(d, "=E3&\"!\""), t("5!"));
    }
    #[test]
    fn aggregates() {
        let d = data();
        assert_eq!(fc(d.clone(), "=SUM(B2:B5;10,\"5\")"), n(30.));
        assert_eq!(fc(d.clone(), "=SUM(C2:C5)").display(), "2.45");
        assert_eq!(fc(d.clone(), "=AVERAGE(B2:B5)"), n(5.));
        assert_eq!(fc(d.clone(), "=AVERAGE(A1:A2)"), e(Error::Num));
        assert_eq!(fc(d.clone(), "=MIN(B2:B5)"), n(3.));
        assert_eq!(fc(d.clone(), "=MAX(B2:B5;8)"), n(8.));
        assert_eq!(fc(d.clone(), "=MAX(A1:A3)"), n(0.));
        assert_eq!(fc(d.clone(), "=COUNT(B1:C5)"), n(6.));
        assert_eq!(fc(d.clone(), "=COUNT(1,\"2\",\"x\")"), n(2.));
        assert_eq!(fc(d.clone(), "=COUNTA(A1:C5)"), n(14.));
        assert_eq!(fc(d.clone(), "=COUNTBLANK(B1:B5)"), n(1.));
        assert_eq!(fc(d.clone(), "=COUNTBLANK(F1:F10)"), n(10.));
        assert_eq!(fc(json!({"A1":"=1/0"}), "=SUM(A1:A2)"), e(Error::Num));
        assert_eq!(fc(d, "=PRODUCT(B2:B3)"), n(15.));
    }
    #[test]
    fn criteria_functions() {
        let d = data();
        assert_eq!(fc(d.clone(), "=COUNTIF(B2:B5;\">4\")"), n(2.));
        assert_eq!(fc(d.clone(), "=COUNTIF(B2:B5,5)"), n(1.));
        assert_eq!(fc(d.clone(), "=COUNTIF(A2:A5;\"PEER\")"), n(1.));
        assert_eq!(fc(d.clone(), "=COUNTIF(A2:A5;\"*an*\")"), n(1.));
        assert_eq!(fc(d.clone(), "=COUNTIF(A2:A5;\"?eer\")"), n(1.));
        assert_eq!(fc(d.clone(), "=COUNTIF(A2:A5;\"<>appel\")"), n(3.));
        assert_eq!(fc(d.clone(), "=COUNTIF(B2:B5;\"\")"), n(1.));
        assert_eq!(fc(d.clone(), "=COUNTIF(B2:B5;\"<>\")"), n(3.));
        assert_eq!(fc(d.clone(), "=COUNTIF(A2:A5;\"<c\")"), n(2.));
        assert_eq!(fc(d.clone(), "=SUMIF(B2:B5;\">=5\")"), n(12.));
        assert_eq!(fc(d.clone(), "=SUMIF(A2:A5;\"p*\";C2:C5)"), n(0.75));
        assert_eq!(fc(d.clone(), "=SUMIF(B2:B5;\">0\";C2)"), n(1.25));
        assert_eq!(fc(d.clone(), "=AVERAGEIF(B2:B5;\">0\")"), n(5.));
        assert_eq!(fc(d, "=COUNTIF(D1:D4;\">\"&D2)"), n(2.));
    }
    #[test]
    fn logic_functions() {
        let d = data();
        assert_eq!(fc(d.clone(), "=IF(B2>2;\"groot\";\"klein\")"), t("groot"));
        assert_eq!(fc(d.clone(), "=IF(B2>5,\"groot\")"), Val::Bool(false));
        assert_eq!(fc(d.clone(), "=IF(TRUE,,1)"), n(0.));
        assert_eq!(f("=IF(FALSE;1/0;2)"), n(2.));
        assert_eq!(f("=IF(\"x\";1;2)"), e(Error::Value));
        assert_eq!(fc(d.clone(), "=IFS(B2>5;\"a\";B2>2;\"b\";TRUE;\"c\")"), t("b"));
        assert_eq!(f("=IFS(FALSE;1)"), e(Error::NA));
        assert_eq!(f("=IFS(TRUE)"), e(Error::Parse));
        assert_eq!(f("=IFERROR(1/0;\"deling\")"), t("deling"));
        assert_eq!(f("=IFERROR(4;0)"), n(4.));
        assert_eq!(f("=IFNA(MATCH(9;D1:D2;0);\"nee\")"), t("nee"));
        assert_eq!(fc(d.clone(), "=AND(B2>1;B3>1)"), Val::Bool(true));
        assert_eq!(fc(d.clone(), "=AND(E1:E2)"), Val::Bool(false));
        assert_eq!(fc(d.clone(), "=OR(E1:E2)"), Val::Bool(true));
        assert_eq!(f("=OR(0;0)"), Val::Bool(false));
        assert_eq!(fc(d.clone(), "=AND(A1:A2)"), e(Error::Value));
        assert_eq!(f("=NOT(1)"), Val::Bool(false));
        assert_eq!(f("=XOR(TRUE;TRUE;TRUE)"), Val::Bool(true));
        assert_eq!(f("=TRUE()"), Val::Bool(true));
        assert_eq!(f("=CHOOSE(2;\"a\";\"b\")"), t("b"));
        assert_eq!(fc(d.clone(), "=ISBLANK(B4)"), Val::Bool(true));
        assert_eq!(fc(d.clone(), "=ISBLANK(A2)"), Val::Bool(false));
        assert_eq!(fc(d.clone(), "=ISNUMBER(B2)"), Val::Bool(true));
        assert_eq!(fc(d.clone(), "=ISNUMBER(E3)"), Val::Bool(false));
        assert_eq!(fc(d.clone(), "=ISTEXT(A2)"), Val::Bool(true));
        assert_eq!(fc(d, "=ISERROR(C5*2)"), Val::Bool(true));
        assert_eq!(f("=ISERROR(1)"), Val::Bool(false));
        assert_eq!(f("=ISNA(MATCH(1;A1:A2;0))"), Val::Bool(true));
    }
    #[test]
    fn indirect_address_offset() {
        let d = json!({"A1":"3","B3":"hallo","C1":"B","C2":"2","D1":"D2","D2":"=D1"});
        assert_eq!(fc(d.clone(), "=INDIRECT(\"B\"&A1)"), t("hallo"));
        assert_eq!(fc(d.clone(), "=INDIRECT(C1&\"3\")"), t("hallo"));
        assert_eq!(fc(d.clone(), "=INDIRECT(\"$b$3\")"), t("hallo"));
        assert_eq!(fc(d.clone(), "=INDIRECT(\"R3C2\";FALSE)"), t("hallo"));
        assert_eq!(fc(d.clone(), "=SUM(INDIRECT(\"A1:A\"&A1))"), n(3.));
        assert_eq!(fc(d.clone(), "=INDIRECT(\"ZZ1\")"), e(Error::Ref));
        assert_eq!(fc(d.clone(), "=INDIRECT(\"hallo\")"), e(Error::Ref));
        assert_eq!(fc(d.clone(), "=INDIRECT(\"B\"&A1+200)"), e(Error::Ref));
        assert_eq!(f("=ADDRESS(3;2)"), t("$B$3"));
        assert_eq!(f("=ADDRESS(3;2;4)"), t("B3"));
        assert_eq!(f("=ADDRESS(3;28;2)"), t("AB$3"));
        assert_eq!(f("=ADDRESS(3;2;3)"), t("$B3"));
        assert_eq!(f("=ADDRESS(3;2;1;FALSE)"), t("R3C2"));
        assert_eq!(f("=ADDRESS(1;1;1;TRUE;\"Blad 1\")"), t("'Blad 1'!$A$1"));
        assert_eq!(f("=ADDRESS(0;1)"), e(Error::Value));
        assert_eq!(fc(d.clone(), "=INDIRECT(ADDRESS(3;2))"), t("hallo"));
        assert_eq!(fc(d.clone(), "=OFFSET(A1;2;1)"), t("hallo"));
        assert_eq!(fc(json!({"A1":"1","A2":"2","A3":"3"}), "=SUM(OFFSET(A1;1;0;2;1))"), n(5.));
        assert_eq!(fc(d.clone(), "=OFFSET(A1;-1;0)"), e(Error::Ref));
        assert_eq!(fc(d.clone(), "=OFFSET(A1;0;0;0)"), e(Error::Ref));
        assert_eq!(fc(d.clone(), "=SUM(A1:OFFSET(A1;2;0))"), n(3.));
        assert_eq!(fc(d.clone(), "=ROW(B3)+COLUMN(B3)"), n(5.));
        assert_eq!(fc(d.clone(), "=ROW()"), n(100.));
        assert_eq!(fc(d.clone(), "=COLUMN()"), n(26.));
        assert_eq!(fc(d, "=ROWS(A1:B4)*COLUMNS(A1:C1)"), n(12.));
    }
    #[test]
    fn lookups() {
        let d = data();
        assert_eq!(fc(d.clone(), "=MATCH(\"peer\";A1:A5;0)"), n(3.));
        assert_eq!(fc(d.clone(), "=MATCH(\"b*\";A1:A5;0)"), n(5.));
        assert_eq!(fc(d.clone(), "=MATCH(25;D1:D4)"), n(2.));
        assert_eq!(fc(d.clone(), "=MATCH(40;D1:D4;1)"), n(4.));
        assert_eq!(fc(d.clone(), "=MATCH(5;D1:D4;1)"), e(Error::NA));
        assert_eq!(fc(json!({"A1":"40","A2":"30","A3":"20"}), "=MATCH(25;A1:A3;-1)"), n(2.));
        assert_eq!(fc(d.clone(), "=MATCH(1;A1:B2;0)"), e(Error::NA));
        assert_eq!(fc(d.clone(), "=MATCH(\"x\";B1:D1;0)"), e(Error::NA));
        assert_eq!(fc(d.clone(), "=INDEX(A1:C5;3;2)"), n(5.));
        assert_eq!(fc(d.clone(), "=INDEX(A1:A5;2)"), t("appel"));
        assert_eq!(fc(d.clone(), "=INDEX(A1:C1;3)"), t("Prijs"));
        assert_eq!(fc(d.clone(), "=SUM(INDEX(A1:C5;0;2))"), n(15.));
        assert_eq!(fc(d.clone(), "=INDEX(A1:C5;9;1)"), e(Error::Ref));
        assert_eq!(fc(d.clone(), "=INDEX(C1:C5;MATCH(\"kiwi\";A1:A5;0))"), n(1.2));
        assert_eq!(fc(d.clone(), "=VLOOKUP(\"PEER\";A1:C5;3;FALSE)"), n(0.75));
        assert_eq!(fc(d.clone(), "=VLOOKUP(\"druif\";A1:C5;3;0)"), e(Error::NA));
        assert_eq!(fc(d.clone(), "=VLOOKUP(\"peer\";A1:C5;4;0)"), e(Error::Ref));
        assert_eq!(fc(d.clone(), "=VLOOKUP(\"peer\";A1:C5;0;0)"), e(Error::Value));
        let grades = json!({"A1":"0","B1":"F","A2":"55","B2":"C","A3":"70","B3":"B","A4":"85","B4":"A"});
        assert_eq!(fc(grades.clone(), "=VLOOKUP(72;A1:B4;2)"), t("B"));
        assert_eq!(fc(grades.clone(), "=VLOOKUP(100;A1:B4;2;TRUE)"), t("A"));
        assert_eq!(fc(grades, "=VLOOKUP(-1;A1:B4;2)"), e(Error::NA));
        assert_eq!(fc(d, "=HLOOKUP(\"prijs\";A1:C3;2;FALSE)"), n(0.5));
    }
    #[test]
    fn text_functions() {
        let d = json!({"A1":"  Hallo   wereld  ","A2":"12.5"});
        assert_eq!(f("=LEN(\"héllo\")"), n(5.));
        assert_eq!(f("=LEFT(\"abcdef\";2)"), t("ab"));
        assert_eq!(f("=LEFT(\"abc\")"), t("a"));
        assert_eq!(f("=LEFT(\"abc\";10)"), t("abc"));
        assert_eq!(f("=LEFT(\"abc\";-1)"), e(Error::Value));
        assert_eq!(f("=RIGHT(\"abcdef\";3)"), t("def"));
        assert_eq!(f("=MID(\"abcdef\";2;3)"), t("bcd"));
        assert_eq!(f("=MID(\"abc\";5;3)"), t(""));
        assert_eq!(f("=MID(\"abc\";0;3)"), e(Error::Value));
        assert_eq!(f("=UPPER(\"straße\")"), t("STRASSE"));
        assert_eq!(f("=LOWER(\"ABC\")"), t("abc"));
        assert_eq!(f("=PROPER(\"jan de VRIES\")"), t("Jan De Vries"));
        assert_eq!(fc(d.clone(), "=TRIM(A1)"), t("Hallo wereld"));
        assert_eq!(fc(d.clone(), "=CONCAT(\"a\";1;TRUE;A2)"), t("a1TRUE12.5"));
        assert_eq!(fc(json!({"A1":"x","A2":"y"}), "=CONCATENATE(A1:A2;\"z\")"), t("xyz"));
        assert_eq!(f("=LEN(12.50)"), n(4.));
        assert_eq!(fc(d.clone(), "=VALUE(A2)*2"), n(25.));
        assert_eq!(f("=VALUE(\"abc\")"), e(Error::Value));
        assert_eq!(f("=VALUE(\"10%\")"), n(0.1));
        assert_eq!(f("=TEXT(1234.567;\"#,##0.00\")"), t("1,234.57"));
        assert_eq!(f("=TEXT(1234.5;\"0\")"), t("1235"));
        assert_eq!(f("=TEXT(0.256;\"0.0%\")"), t("25.6%"));
        assert_eq!(f("=TEXT(5;\"000\")"), t("005"));
        assert_eq!(f("=TEXT(2.5;\"€ 0.00\")"), t("€ 2.50"));
        assert_eq!(f("=TEXT(-3.14159;\"0.##\")"), t("-3.14"));
        assert_eq!(f("=TEXT(3;\"0.##\")"), t("3"));
        assert_eq!(f("=TEXT(1234567;\"#,##0\")"), t("1,234,567"));
        assert_eq!(f("=TEXT(46331;\"dd-mm-yyyy\")"), t("05-11-2026"));
        assert_eq!(f("=TEXT(46331.5;\"d mmmm yyyy hh:mm\")"), t("5 november 2026 12:00"));
        assert_eq!(f("=TEXT(\"abc\";\"0\")"), t("abc"));
    }
    #[test]
    fn math_and_dates() {
        assert_eq!(f("=ROUND(2.675;2)"), n(2.68));
        assert_eq!(f("=ROUND(-2.5;0)"), n(-3.));
        assert_eq!(f("=ROUND(1234;-2)"), n(1200.));
        assert_eq!(f("=ROUND(3.7)"), n(4.));
        assert_eq!(f("=ROUNDUP(3.21;1)"), n(3.3));
        assert_eq!(f("=ROUNDDOWN(-3.29;1)"), n(-3.2));
        assert_eq!(f("=ABS(-4)"), n(4.));
        assert_eq!(f("=INT(-3.5)"), n(-4.));
        assert_eq!(f("=INT(3.9)"), n(3.));
        assert_eq!(f("=MOD(10;3)"), n(1.));
        assert_eq!(f("=MOD(-3;2)"), n(1.));
        assert_eq!(f("=MOD(3;-2)"), n(-1.));
        assert_eq!(f("=MOD(1;0)"), e(Error::Num));
        assert_eq!(f("=SQRT(16)"), n(4.));
        assert_eq!(f("=SQRT(-1)"), e(Error::Num));
        assert_eq!(f("=POWER(2;10)"), n(1024.));
        assert_eq!(f("=TODAY()"), n(46331.));
        assert_eq!(f("=DATE(2026;11;5)"), n(46331.));
        assert_eq!(f("=DATE(2026;13;1)"), f("=DATE(2027;1;1)"));
        assert_eq!(f("=DATE(2026;3;0)"), f("=DATE(2026;2;28)"));
        assert_eq!(f("=YEAR(TODAY())*100+MONTH(TODAY())"), n(202611.));
        assert_eq!(f("=DAY(TODAY()+1)"), n(6.));
        assert_eq!(f("=WEEKDAY(DATE(2026;11;5))"), n(5.));
        assert_eq!(f("=TODAY()-DATE(2026;11;1)"), n(4.));
    }
    #[test]
    fn cycles_including_dynamic_references() {
        let d = json!({"A1":"=A2","A2":"=A1","B1":"=B1+1","C1":"=INDIRECT(\"C\"&2)","C2":"=C1",
                       "D1":"=SUM(OFFSET(D1;1;0;2;1))","D2":"1","E1":"=IFERROR(E2;0)","E2":"=E1",
                       "F1":"=A1+1","G1":"=INDIRECT(\"G2\")","G2":"5","H1":"=SUM(H2:H3)","H2":"=H1"});
        let mut s = Sheet::new(&d);
        for k in ["A1", "A2", "B1", "C1", "C2", "E1", "E2", "F1", "H1", "H2"] {
            assert_eq!(s.value_of(k), e(Error::Cycle), "{k}");
        }
        assert_eq!(s.value_of("D1"), n(1.));
        assert_eq!(s.value_of("G1"), n(5.));
        let mut s = Sheet::new(&d);
        assert_eq!(s.value_of("E2"), e(Error::Cycle));
        assert_eq!(s.value_of("E1"), e(Error::Cycle));
        // D1's OFFSET range includes D1 itself when it starts at row 0.
        let self_range = json!({"D1":"=SUM(OFFSET(D2;-1;0;2;1))","D2":"1"});
        assert_eq!(sheet(self_range, "D1"), e(Error::Cycle));
    }
    #[test]
    fn errors_propagate_and_display() {
        let d = json!({"A1":"=1/0","A2":"=A1+1","A3":"=FOO()","A4":"=MATCH(1;B1:B2;0)"});
        assert_eq!(sheet(d.clone(), "A2"), e(Error::Num));
        assert_eq!(sheet(d.clone(), "A3").display(), "#NAAM");
        assert_eq!(sheet(d, "A4").display(), "#N/B");
        assert_eq!(Val::Bool(true).display(), "TRUE");
        assert_eq!(e(Error::Value).display(), "#WAARDE");
        assert_eq!(e(Error::Ref).display(), "#BEREIK");
    }
    #[test]
    fn evaluate_all_plain_and_typed() {
        let d = json!({"A1":"2","A2":"=A1*2","A3":"=\"x\"&A1","A4":"=A1>1","A5":"=A6","A6":"=A5","A7":"=0.1+0.2"});
        let plain = evaluate_all(&d, false);
        assert_eq!(Json::Object(plain), json!({"A2":"4","A3":"x2","A4":"TRUE","A5":"#CYCLUS","A6":"#CYCLUS","A7":"0.3"}));
        let typed = evaluate_all(&d, true);
        assert_eq!(typed["A2"], json!({"v":"4","t":"n"}));
        assert_eq!(typed["A3"], json!({"v":"x2","t":"s"}));
        assert_eq!(typed["A4"], json!({"v":"TRUE","t":"b"}));
        assert_eq!(typed["A5"], json!({"v":"#CYCLUS","t":"e"}));
        assert!(evaluate_all(&json!(null), true).is_empty());
    }
    #[test]
    fn long_chain_does_not_overflow() {
        let mut m = Map::new();
        m.insert("A1".into(), json!("1"));
        for c in 0..COLS {
            for r in 0..ROWS {
                let k = key((c, r));
                if k == "A1" {
                    continue;
                }
                let prev = if r == 0 { key((c - 1, ROWS - 1)) } else { key((c, r - 1)) };
                m.insert(k, json!(format!("={prev}+1")));
            }
        }
        let cells = Json::Object(m);
        assert_eq!(evaluate(&cells, "Z100"), n(2600.));
        assert_eq!(evaluate_all(&cells, false)["Z100"], json!("2600"));
    }
    /// Every function in Sheet's in-app reference exists here, and every example parses.
    #[test]
    fn kotlin_reference_matches_engine() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../android/sheet/src/main/java/nl/tader/sheet/FormulaReference.kt");
        let Ok(src) = std::fs::read_to_string(path) else { return };
        let mut seen = 0;
        for line in src.lines().filter(|l| l.trim_start().starts_with("F(\"")) {
            let fields: Vec<String> = line.split("\",\"").map(|x| x.replace("\\\"", "\"")).collect();
            let name = fields[0].trim_start().trim_start_matches("F(\"").to_string();
            let example = fields.last().unwrap().trim_end_matches("\"),").to_string();
            assert_ne!(f(&format!("={name}()")), e(Error::Name), "{name} unknown to the engine");
            assert!(example.starts_with('='), "{name}: {example}");
            assert!(parse(&example[1..]).is_ok(), "{name} example does not parse: {example}");
            assert!(example.contains(&name), "{name}: {example}");
            seen += 1;
        }
        assert!(seen >= 60, "only {seen} functions found");
    }
    #[test]
    fn whole_grid_sum() {
        let cells = json!({"A1":"1","Z100":"2","M50":"=SUM(A1:L49)"});
        assert_eq!(sheet(cells, "M50"), n(1.));
    }
}
