//! Expressions in indexes, CHECK constraints, generated columns and defaults.
//!
//! [`Ast::parse`] follows SQLite's grammar and [`Ast::resolve`] its rules for names, so that a
//! damaged definition is refused where SQLite refuses it. [`Expr::eval`] computes only what
//! is certain to be what SQLite computes; anything else is [`Unsure`], and is reported as such.

use crate::func;
use crate::like;
use crate::query;
use crate::sql::{Cur, Quote, Tok};
use crate::value::{Coll, Encoding, Val, compare, portable_decimal, real_as_int, text_to_number};
use std::borrow::Cow;
use std::cmp::Ordering;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Affinity {
    Blob,
    Text,
    Numeric,
    Integer,
    Real,
}

impl Affinity {
    pub fn of_type(ty: &str) -> Affinity {
        let t = ty.to_ascii_lowercase();
        let has = |ws: &[&str]| ws.iter().any(|w| t.contains(w));
        if has(&["int"]) {
            Affinity::Integer
        } else if has(&["char", "clob", "text"]) {
            Affinity::Text
        } else if has(&["blob"]) {
            Affinity::Blob
        } else if has(&["real", "floa", "doub"]) {
            Affinity::Real
        } else {
            Affinity::Numeric
        }
    }
    pub fn is_numeric(self) -> bool {
        matches!(self, Affinity::Numeric | Affinity::Integer | Affinity::Real)
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Cmp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    Is,
    IsNot,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Bin {
    And,
    Or,
    Cmp(Cmp),
    BitAnd,
    BitOr,
    Shl,
    Shr,
    Add,
    Sub,
    Mul,
    Div,
    Rem,
    Concat,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Un {
    Not,
    Neg,
    Plus,
    BitNot,
}

/// What the text says, before names are looked up.
/// What a function call has besides its arguments.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Extra {
    None,
    /// ORDER BY among the arguments.
    Order,
    /// FILTER or OVER.
    Window,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Ast {
    Null,
    Num(String),
    Str(String),
    Blob(Vec<u8>),
    /// CURRENT_TIME and friends.
    Now,
    Var,
    Name(String, Quote),
    Qualified(String, String),
    Vector(Vec<Ast>),
    /// `(SELECT ...)`
    Query,
    /// EXISTS and the like: valid elsewhere, but not in the expressions of tables.
    Rare,
    Un(Un, Box<Ast>),
    Bin(Bin, Box<Ast>, Box<Ast>),
    IsNull(Box<Ast>),
    Between(Box<[Ast; 3]>),
    In(Box<Ast>, Vec<Ast>),
    Case(Option<Box<Ast>>, Vec<(Ast, Ast)>, Option<Box<Ast>>),
    Cast(Box<Ast>, String),
    Collate(Box<Ast>, String),
    /// The flag tells whether ORDER BY, FILTER or OVER was used, which only aggregates allow.
    Call(String, Vec<Ast>, Extra),
}

/// The limit of SQLite for the arguments of a function.
const MAX_ARGS: usize = 1000;
/// Its limit for the columns of a table or an index, and for some other lists.
pub const MAX_COLUMNS: usize = 2000;
/// Its limit for the height of an expression.
const HEIGHT: u32 = 1000;
/// Its limit for what is nested depends on the version and the kind. This is less than any.
pub const NESTING: u32 = 250;

/// Binding strength, from SQLite's grammar.
mod prec {
    pub const OR: u8 = 1;
    pub const AND: u8 = 2;
    pub const NOT: u8 = 3;
    pub const EQ: u8 = 4;
    pub const LT: u8 = 5;
    pub const BIT: u8 = 7;
    pub const ADD: u8 = 8;
    pub const MUL: u8 = 9;
    pub const CONCAT: u8 = 10;
    pub const COLLATE: u8 = 11;
    pub const UNARY: u8 = 12;
}

impl Ast {
    pub fn parse(c: &mut Cur) -> Option<Ast> {
        Ast::expr(c, prec::OR, false, 0)
    }

    /// An expression inside something else.
    pub fn nested(c: &mut Cur, depth: u32) -> Option<Ast> {
        Ast::expr(c, prec::OR, false, depth)
    }

    /// Limits recursion.
    pub fn deeper(depth: u32) -> Option<u32> {
        (depth < NESTING).then_some(depth + 1)
    }

    /// `( expr )`
    pub fn parens(c: &mut Cur) -> Option<Ast> {
        c.need_sym("(")?;
        let e = Ast::parse(c)?;
        c.need_sym(")")?;
        Some(e)
    }

    /// A number, string, blob, NULL or CURRENT_TIME, after an optional sign.
    pub fn signed_term(c: &mut Cur) -> Option<Ast> {
        let sign = [("-", Un::Neg), ("+", Un::Plus)].into_iter().find(|(s, _)| c.sym(s));
        let term = Ast::term(c)?;
        Some(match sign {
            Some((_, op)) => Ast::signed(op, term),
            None => term,
        })
    }

    /// SQLite drops a plus that follows another sign.
    fn signed(op: Un, a: Ast) -> Ast {
        match a {
            Ast::Un(Un::Plus, a) if op != Un::BitNot => Ast::Un(op, a),
            a => Ast::Un(op, Box::new(a)),
        }
    }

    fn term(c: &mut Cur) -> Option<Ast> {
        let t = c.peek()?;
        let a = match t {
            Tok::Num(n) => Ast::Num(n.clone()),
            Tok::Str(s) => Ast::Str(s.clone()),
            Tok::Blob(b) => Ast::Blob(b.clone()),
            t if t.is_kw("null") => Ast::Null,
            t if ["current_date", "current_time", "current_timestamp"].iter().any(|w| t.is_kw(w)) => Ast::Now,
            _ => return None,
        };
        c.i += 1;
        // SQLite does not see at once that 0_0 is zero, and neither that +0 is.
        let hidden = matches!(a, Ast::Num(_)) && c.text(c.i - 1).contains('_');
        Some(if hidden { Ast::Un(Un::Plus, Box::new(a)) } else { a })
    }

    /// Parses operators that bind at least as strongly as `min`. With `no_and`, a top-level
    /// AND ends the expression: it belongs to a BETWEEN.
    fn expr(c: &mut Cur, min: u8, no_and: bool, depth: u32) -> Option<Ast> {
        let depth = depth + 1;
        if depth > NESTING {
            return None;
        }
        // Like SQLite, count what is inside, too: a tree of any height would overflow the stack.
        let before = std::mem::take(&mut c.high);
        let open = c.at_sym("(");
        let mut lhs = Ast::prefix(c, depth)?;
        // Parentheses as such are not part of the tree.
        let mut height = std::mem::take(&mut c.high);
        let mut more = u32::from(!open || matches!(lhs, Ast::Vector(_) | Ast::Query));
        loop {
            height = height.max(std::mem::take(&mut c.high)) + more;
            more = 1;
            if height > HEIGHT {
                return None;
            }
            let Some(t) = c.peek() else { break };
            let bin = |op, p| Some((op, p));
            let op = match t {
                Tok::Sym(s) => match *s {
                    "=" | "==" => bin(Bin::Cmp(Cmp::Eq), prec::EQ),
                    "<>" | "!=" => bin(Bin::Cmp(Cmp::Ne), prec::EQ),
                    "<" => bin(Bin::Cmp(Cmp::Lt), prec::LT),
                    "<=" => bin(Bin::Cmp(Cmp::Le), prec::LT),
                    ">" => bin(Bin::Cmp(Cmp::Gt), prec::LT),
                    ">=" => bin(Bin::Cmp(Cmp::Ge), prec::LT),
                    "&" => bin(Bin::BitAnd, prec::BIT),
                    "|" => bin(Bin::BitOr, prec::BIT),
                    "<<" => bin(Bin::Shl, prec::BIT),
                    ">>" => bin(Bin::Shr, prec::BIT),
                    "+" => bin(Bin::Add, prec::ADD),
                    "-" => bin(Bin::Sub, prec::ADD),
                    "*" => bin(Bin::Mul, prec::MUL),
                    "/" => bin(Bin::Div, prec::MUL),
                    "%" => bin(Bin::Rem, prec::MUL),
                    "||" => bin(Bin::Concat, prec::CONCAT),
                    "->" | "->>" if prec::CONCAT >= min => {
                        c.i += 1;
                        let rhs = Ast::expr(c, prec::CONCAT + 1, false, depth)?;
                        lhs = Ast::Call(s.to_string(), vec![lhs, rhs], Extra::None);
                        continue;
                    }
                    _ => None,
                },
                t if t.is_kw("and") && !no_and => bin(Bin::And, prec::AND),
                t if t.is_kw("or") => bin(Bin::Or, prec::OR),
                _ => None,
            };
            if let Some((op, p)) = op {
                if p < min {
                    break;
                }
                c.i += 1;
                let rhs = Ast::expr(c, p + 1, false, depth)?;
                lhs = Ast::Bin(op, Box::new(lhs), Box::new(rhs));
                if let Some(v) = lhs.folded() {
                    (lhs, height, c.high) = (v, 0, 0);
                }
                continue;
            }
            if t.is_kw("collate") {
                if prec::COLLATE < min {
                    break;
                }
                c.i += 1;
                lhs = Ast::Collate(Box::new(lhs), c.next()?.plain_name()?.to_string());
                continue;
            }
            let negated = t.is_kw("not");
            let word = if negated { c.peek2()? } else { t };
            let known = ["is", "isnull", "notnull", "null", "between", "in", "like", "glob", "regexp", "match"];
            let Some(word) = known.into_iter().find(|w| word.is_kw(w)) else { break };
            if (negated && matches!(word, "is" | "isnull" | "notnull")) || (!negated && word == "null") {
                break;
            }
            if min > if negated { prec::NOT } else { prec::EQ } {
                break;
            }
            c.i += 1 + usize::from(negated);
            // NOT LIKE is NOT with LIKE inside, but NOT NULL is one thing.
            more += u32::from(negated && word != "null");
            let not = |a: Ast, n: bool| if n { Ast::Un(Un::Not, Box::new(a)) } else { a };
            let operand = |c: &mut Cur| Ast::expr(c, prec::EQ + 1, false, depth);
            lhs = match word {
                "isnull" => Ast::IsNull(Box::new(lhs)),
                "notnull" | "null" => not(Ast::IsNull(Box::new(lhs)), true),
                "is" => {
                    let mut op = if c.kw("not") { Cmp::IsNot } else { Cmp::Is };
                    if c.kw("distinct") {
                        c.need(&["from"])?;
                        op = if op == Cmp::Is { Cmp::IsNot } else { Cmp::Is };
                    }
                    Ast::Bin(Bin::Cmp(op), Box::new(lhs), Box::new(operand(c)?))
                }
                "between" => {
                    let lo = Ast::expr(c, prec::OR, true, depth)?;
                    c.need(&["and"])?;
                    let hi = operand(c)?;
                    not(Ast::Between(Box::new([lhs, lo, hi])), negated)
                }
                "in" => {
                    let list = if !c.sym("(") {
                        // A table, or a function that returns one.
                        query::table(c)?;
                        if c.sym("(") {
                            Ast::list(c, depth)?;
                        }
                        vec![Ast::Rare]
                    } else if query::at_select(c) {
                        query::select(c, Ast::deeper(depth)?)?;
                        c.need_sym(")")?;
                        vec![Ast::Rare]
                    } else {
                        let list = Ast::list(c, depth)?;
                        // Rows are compared with rows of the same size, for which SQLite makes a query
                        // of them, or with a query.
                        match (&lhs, &list[..]) {
                            (Ast::Vector(_), []) => list,
                            (Ast::Vector(_), [Ast::Query]) => vec![Ast::Rare],
                            (Ast::Vector(l), _) => {
                                let fits = |r: &Ast| matches!(r, Ast::Vector(r) if r.len() == l.len());
                                list.iter().all(fits).then(|| vec![Ast::Rare])?
                            }
                            _ => list,
                        }
                    };
                    not(Ast::In(Box::new(lhs), list), negated)
                }
                name => {
                    let mut args = vec![operand(c)?, lhs];
                    if c.kw("escape") {
                        args.push(operand(c)?);
                    }
                    not(Ast::Call(name.to_string(), args, Extra::None), negated)
                }
            };
            if let Some(v) = lhs.folded() {
                (lhs, height, c.high, more) = (v, 0, 0, 1);
            }
        }
        c.high = before.max(height);
        Some(lhs)
    }

    /// Expressions up to a closing parenthesis, possibly none.
    fn list(c: &mut Cur, depth: u32) -> Option<Vec<Ast>> {
        let mut list = vec![];
        if c.sym(")") {
            return Some(list);
        }
        loop {
            list.push(Ast::expr(c, prec::OR, false, depth)?);
            if c.sym(")") {
                return Some(list);
            }
            c.need_sym(",")?;
        }
    }

    fn prefix(c: &mut Cur, depth: u32) -> Option<Ast> {
        if let Some(t) = Ast::term(c) {
            // 'a'.b names a column of table a.
            return match (&t, c.at_sym(".")) {
                (Ast::Str(s), true) => Ast::qualified(c, s),
                _ => Some(t),
            };
        }
        let any = |c: &mut Cur| Ast::expr(c, prec::OR, false, depth);
        let t = c.next()?;
        for (s, op) in [("-", Un::Neg), ("+", Un::Plus), ("~", Un::BitNot)] {
            if t.is_sym(s) {
                return Some(Ast::signed(op, Ast::expr(c, prec::UNARY, false, depth)?));
            }
        }
        if t.is_kw("not") {
            return Some(Ast::Un(Un::Not, Box::new(Ast::expr(c, prec::NOT, false, depth)?)));
        }
        if t.is_sym("(") {
            if query::at_select(c) {
                query::select(c, Ast::deeper(depth)?)?;
                c.need_sym(")")?;
                return Some(Ast::Query);
            }
            let mut list = Ast::list(c, depth)?;
            return if list.len() > 1 { Some(Ast::Vector(list)) } else { list.pop() };
        }
        if let Tok::Var(ok) = t {
            return ok.then_some(Ast::Var);
        }
        if t.is_kw("case") {
            let base = if c.at("when") { None } else { Some(Box::new(any(c)?)) };
            let mut arms = vec![];
            while c.kw("when") {
                let when = any(c)?;
                c.need(&["then"])?;
                arms.push((when, any(c)?));
            }
            let other = if c.kw("else") { Some(Box::new(any(c)?)) } else { None };
            c.need(&["end"])?;
            return (!arms.is_empty()).then_some(Ast::Case(base, arms, other));
        }
        if t.is_kw("cast") {
            c.need_sym("(")?;
            let e = any(c)?;
            c.need(&["as"])?;
            let ty = type_name(c)?;
            c.need_sym(")")?;
            return Some(Ast::Cast(Box::new(e), ty));
        }
        if t.is_kw("raise") {
            c.need_sym("(")?;
            if !c.kw("ignore") {
                c.one_of(&["rollback", "abort", "fail"])?;
                c.need_sym(",")?;
                any(c)?;
            }
            c.need_sym(")")?;
            return Some(Ast::Rare);
        }
        if t.is_kw("exists") {
            query::subquery(c, depth)?;
            return Some(Ast::Rare);
        }
        let Tok::Id(name, quote) = t else { return None };
        t.name()?;
        if c.at_sym(".") {
            return Ast::qualified(c, name);
        }
        if !c.sym("(") {
            return Some(Ast::Name(name.clone(), *quote));
        }
        let distinct = c.kw("distinct");
        // Neither these nor * are refused where they make no difference.
        let all = distinct || c.kw("all");
        let mut ordered = false;
        let mut args = vec![];
        if !all && c.sym("*") {
            c.need_sym(")")?;
        } else if !c.sym(")") {
            let empty = c.at("order");
            if !empty {
                args.push(any(c)?);
            }
            while !empty && c.sym(",") {
                args.push(any(c)?);
            }
            if c.kw("order") {
                c.need(&["by"])?;
                (query::sort_list(c, depth)? <= MAX_COLUMNS || empty).then_some(())?;
                // Without arguments, SQLite forgets it.
                ordered = !empty;
            }
            c.need_sym(")")?;
        }
        let special = match query::filter_over(c, distinct, ordered, depth)? {
            true => Extra::Window,
            false if ordered => Extra::Order,
            false => Extra::None,
        };
        if args.len() > MAX_ARGS {
            return None;
        }
        Some(Ast::Call(name.clone(), args, special))
    }

    fn qualified(c: &mut Cur, table: &str) -> Option<Ast> {
        c.need_sym(".")?;
        let col = c.name()?;
        if c.sym(".") {
            // SQLite ignores the name of the database.
            return Some(Ast::Qualified(col.to_string(), c.name()?.to_string()));
        }
        Some(Ast::Qualified(table.to_string(), col.to_string()))
    }

    /// True if SQLite would accept this as a DEFAULT, in which names are never looked up.
    pub fn is_constant(&self) -> bool {
        match self {
            Ast::Name(n, q) => as_bool(n, *q).is_some(),
            Ast::Qualified(..) | Ast::Rare | Ast::Query | Ast::Call(.., Extra::Window) => false,
            a => a.children().iter().all(|c| c.is_constant()),
        }
    }

    fn children(&self) -> Vec<&Ast> {
        match self {
            Ast::Null | Ast::Num(_) | Ast::Str(_) | Ast::Blob(_) | Ast::Now | Ast::Var => vec![],
            Ast::Name(..) | Ast::Qualified(..) | Ast::Rare | Ast::Query => vec![],
            Ast::Un(_, a) | Ast::IsNull(a) | Ast::Cast(a, _) | Ast::Collate(a, _) => vec![a],
            Ast::Bin(_, a, b) => vec![a, b],
            Ast::Between(v) => v.iter().collect(),
            Ast::Vector(v) => v.iter().collect(),
            Ast::In(a, v) => std::iter::once(&**a).chain(v).collect(),
            Ast::Case(b, arms, e) => {
                b.iter().chain(e).map(|x| &**x).chain(arms.iter().flat_map(|(w, t)| [w, t])).collect()
            }
            Ast::Call(_, args, _) => args.iter().collect(),
        }
    }

    /// The value of a literal with an optional sign.
    pub fn literal(&self, enc: Encoding) -> Option<Val<'static>> {
        Some(match self {
            Ast::Null => Val::Null,
            Ast::Str(s) => Val::Text(Cow::Owned(enc.encode_schema(s)?)),
            Ast::Blob(b) => Val::Blob(Cow::Owned(b.clone())),
            Ast::Num(n) => number(n, false)?,
            Ast::Un(Un::Neg, a) => match &**a {
                Ast::Num(n) => number(n, true)?,
                _ => return None,
            },
            Ast::Name(n, q) => Val::Int(as_bool(n, *q)?.into()),
            _ => return None,
        })
    }
}

/// The words of a type and its arguments, if any.
pub fn type_name(c: &mut Cur) -> Option<String> {
    let from = c.i;
    while c.peek().is_some_and(|t| t.plain_name().is_some()) {
        c.i += 1;
    }
    if c.i > from && c.sym("(") {
        for n in 0.. {
            let _ = c.sym("-") || c.sym("+");
            let at = c.i;
            let Tok::Num(_) = c.next()? else { return None };
            // Allowed in all other numbers.
            if c.text(at).contains('_') {
                return None;
            }
            if n == 1 || !c.at_sym(",") {
                break;
            }
            c.i += 1;
        }
        c.need_sym(")")?;
    }
    Some(type_text(c, from).0)
}

pub struct ColumnType {
    pub name: String,
    /// Text was dropped from it, which no STRICT table allows.
    pub dropped: bool,
    /// There is one, even if it is empty.
    pub some: bool,
}

/// SQLite reads GENERATED ALWAYS as a part of it, and then removes it.
pub fn column_type(c: &mut Cur) -> Option<ColumnType> {
    let from = c.i;
    type_name(c)?;
    let end = c.i;
    if end >= from + 2 && c.t[end - 1].is_kw("always") && c.t[end - 2].is_kw("generated") {
        c.i = end - 2;
    }
    let (name, dropped) = type_text(c, from);
    let some = c.i > from;
    c.i = end;
    Some(ColumnType { name, dropped, some })
}

/// Everything from token `from` counts, even comments.
fn type_text(c: &Cur, from: usize) -> (String, bool) {
    let text = c.text(from);
    let quotes = ['"', '\'', '`', '['];
    let Some(inside) = text.strip_prefix(quotes) else { return (text.to_string(), false) };
    let mut rest = inside.chars();
    rest.next_back();
    if !rest.as_str().contains(quotes) {
        // SQLite takes the last character for the closing quote, whatever it is: [a] b is "a] ".
        return (rest.as_str().to_string(), false);
    }
    // Otherwise only the part in quotes counts.
    (c.t[from].plain_name().unwrap_or_default().to_string(), true)
}

fn as_bool(name: &str, q: Quote) -> Option<bool> {
    let is = |w| q == Quote::None && name.eq_ignore_ascii_case(w);
    if is("true") { Some(true) } else { is("false").then_some(false) }
}

fn is_hex(n: &str) -> bool {
    n.starts_with("0x") || n.starts_with("0X")
}

fn is_integer(n: &str) -> bool {
    is_hex(n) || n.bytes().all(|c| c.is_ascii_digit())
}

/// The default that is written as this integer, perhaps one that is too large.
fn whole(n: &str, aff: Affinity, enc: Encoding) -> Result<Val<'static>, Unsure> {
    let v = match n.parse() {
        Ok(i) => Val::Int(i),
        Err(_) => Val::Text(Cow::Owned(enc.encode(n))),
    };
    let aff = if aff == Affinity::Blob { Affinity::Numeric } else { aff };
    apply_affinity(v, aff, enc)
}

fn number(n: &str, neg: bool) -> Option<Val<'static>> {
    if let Some(hex) = n.get(2..).filter(|_| is_hex(n)) {
        let v = u64::from_str_radix(hex, 16).ok()? as i64;
        return if neg { v.checked_neg() } else { Some(v) }.map(Val::Int);
    }
    let s = if neg { format!("-{n}") } else { n.to_string() };
    if n.bytes().all(|c| c.is_ascii_digit())
        && let Ok(i) = s.parse()
    {
        return Some(Val::Int(i));
    }
    // Keep the written type: 1.0 is a real, 1 is an integer.
    portable_decimal(n).then(|| s.parse().map(Val::Real).ok())?
}

pub struct ColInfo {
    pub name: String,
    pub affinity: Affinity,
    pub coll: Coll,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Place {
    Check,
    PartialIndex,
    IndexKey,
    Generated,
}

/// Where names are looked up.
pub struct Scope<'a> {
    pub table: &'a str,
    pub cols: &'a [ColInfo],
    pub rowid: bool,
    pub rowid_alias: Option<usize>,
    pub place: Place,
    pub enc: Encoding,
}

/// How a comparison treats its operands.
#[derive(Clone, PartialEq, Debug)]
pub struct Rule {
    aff: Option<Affinity>,
    coll: Coll,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Func {
    Coalesce,
    NullIf,
    Lower,
    Upper,
    Length,
    Abs,
    TypeOf,
    Substr,
    Like,
    Glob,
    Trim,
    TrimStart,
    TrimEnd,
    Replace,
    Instr,
    Round,
    Min,
    Max,
    Hex,
    Sign,
    JsonValid,
    JsonExtract,
    /// `->>`
    JsonValue,
    /// `->`
    JsonPart,
    /// `json(x)`
    Json,
    JsonType,
    JsonArrayLength,
    Date,
    Time,
    DateTime,
    JulianDay,
    UnixEpoch,
    StrFTime,
    Unicode,
    Char,
    Quote,
    Format,
    Concat,
    ConcatWs,
    OctetLength,
    Unhex,
    ZeroBlob,
    Ceil,
    Floor,
    Trunc,
    Sqrt,
    Mod,
    Pi,
    /// `likely(x)` and the like: x, but without its collation.
    Same,
    /// Not computed here, and SQLite may stop with an error.
    Raises,
}

#[derive(Clone, Debug)]
pub enum Expr {
    Val(Val<'static>),
    /// Valid, but with a value that is not computed here; perhaps because of a function
    /// that SQLite itself does not have.
    Opaque(Option<String>, Vec<Expr>),
    Col(usize),
    Rowid,
    Un(Un, Box<Expr>),
    Bin(Bin, Box<Expr>, Box<Expr>),
    Cmp(Cmp, Box<Expr>, Box<Expr>, Rule),
    Truth(Box<Expr>, bool, bool),
    IsNull(Box<Expr>),
    Between(Box<[Expr; 3]>, Rule, Rule),
    In(Box<Expr>, Vec<Expr>, Rule),
    Case(Option<Box<Expr>>, Vec<(Expr, Expr, Rule)>, Option<Box<Expr>>),
    Cast(Box<Expr>, Affinity),
    Collate(Box<Expr>, Coll),
    Call(Func, Vec<Expr>, Coll),
}

/// The value could not be determined with certainty.
#[derive(Debug, PartialEq)]
pub struct Unsure;

/// Functions of SQLite, with the least and greatest number of arguments. Those marked `n`
/// are not deterministic and only allowed in CHECK; others, such as aggregates, never are.
const FUNCTIONS: &str = "-> 2 2 ->> 2 2 abs 1 1 acos 1 1 acosh 1 1 asin 1 1 asinh 1 1 atan 1 1 atan2 2 2 atanh 1 1 \
    ceil 1 1 ceiling 1 1 char 0 * coalesce 2 * concat 1 * concat_ws 2 * cos 1 1 cosh 1 1 date 0 * datetime 0 * \
    degrees 1 1 exp 1 1 floor 1 1 format 0 * glob 2 2 hex 1 1 if 2 * ifnull 2 2 iif 2 * instr 2 2 json 1 1 \
    json_array 0 * json_array_insert 0 * json_array_length 1 2 json_error_position 1 1 json_extract 0 * \
    json_insert 0 * json_object 0 * json_patch 2 2 json_pretty 1 2 json_quote 1 1 json_remove 0 * json_replace 0 * \
    json_set 0 * json_type 1 2 json_valid 1 2 jsonb 1 1 jsonb_array 0 * jsonb_array_insert 0 * jsonb_extract 0 * \
    jsonb_insert 0 * jsonb_object 0 * jsonb_patch 2 2 jsonb_remove 0 * jsonb_replace 0 * jsonb_set 0 * \
    julianday 0 * length 1 1 like 2 3 likelihood 2 2 likely 1 1 ln 1 1 log 1 2 log10 1 1 log2 1 1 lower 1 1 ltrim 1 2 max 2 * \
    min 2 * mod 2 2 nullif 2 2 octet_length 1 1 pi 0 0 pow 2 2 power 2 2 printf 0 * quote 1 1 radians 1 1 \
    replace 3 3 round 1 2 rtrim 1 2 sign 1 1 sin 1 1 sinh 1 1 sqrt 1 1 strftime 0 * substr 2 3 substring 2 3 \
    subtype 1 1 tan 1 1 tanh 1 1 time 0 * timediff 2 2 trim 1 2 trunc 1 1 typeof 1 1 unhex 1 2 unicode 1 1 \
    unistr 1 1 unistr_quote 1 1 unixepoch 0 * unlikely 1 1 upper 1 1 zeroblob 1 1 \
    changes 0 n last_insert_rowid 0 n random 0 n randomblob 1 n sqlite_compileoption_get 1 n \
    sqlite_compileoption_used 1 n sqlite_source_id 0 n sqlite_version 0 n total_changes 0 n \
    avg - - count - - cume_dist - - dense_rank - - first_value - - group_concat - - json_group_array - - \
    json_group_object - - jsonb_group_array - - jsonb_group_object - - lag - - last_value - - lead - - \
    load_extension - - match 2 n nth_value - - ntile - - percent_rank - - rank - - row_number - - \
    sqlite_log - - string_agg - - sum - - total - -";

/// Functions that are not computed here and may stop with an error instead of a result, besides those of JSON:
/// for dates, because 'now' is forbidden here.
const RAISING: &str = "unistr match timediff";

/// Whether SQLite accepts the call; `None` if it has no such function.
fn call_allowed(name: &str, args: usize, place: Place) -> Option<bool> {
    let words: Vec<&str> = FUNCTIONS.split_ascii_whitespace().collect();
    let [_, min, max] = *words.as_chunks::<3>().0.iter().find(|w| name.eq_ignore_ascii_case(w[0]))?;
    let Ok(min) = min.parse::<usize>() else { return Some(false) };
    Some(match max {
        "*" => args >= min,
        "n" => args == min && place == Place::Check,
        max => args >= min && max.parse().is_ok_and(|m: usize| args <= m),
    })
}

impl Ast {
    /// Looks up names. `None` if SQLite would refuse the expression in this place.
    pub fn resolve(&self, s: &Scope) -> Option<Expr> {
        let sub = |a: &Ast| a.resolve(s).map(Box::new);
        let col = |n: &str| s.cols.iter().position(|c| c.name.eq_ignore_ascii_case(n));
        let column = |n: &str| {
            col(n).map(Expr::Col).or_else(|| {
                let ok = s.rowid && is_rowid(n) && matches!(s.place, Place::Check | Place::PartialIndex);
                ok.then(|| s.rowid_alias.map_or(Expr::Rowid, Expr::Col))
            })
        };
        Some(match self {
            Ast::Null | Ast::Str(_) | Ast::Blob(_) | Ast::Num(_) => match self.literal(s.enc) {
                Some(v) => Expr::Val(v),
                None if matches!(self, Ast::Num(n) if is_hex(n)) => return None,
                None => Expr::Opaque(None, vec![]),
            },
            Ast::Now => return (s.place == Place::Check).then_some(Expr::Opaque(None, vec![])),
            Ast::Var | Ast::Rare | Ast::Query => return None,
            // Not where it is used as a value, but SQLite only notices that when it wants to compute it.
            Ast::Vector(v) => {
                let parts: Option<Vec<_>> = v.iter().map(|x| x.resolve(s)).collect();
                Expr::Opaque(Some(ROW_VALUE.into()), parts?)
            }
            Ast::Name(n, q) => match column(n) {
                Some(c) => c,
                None if *q == Quote::Double => match s.enc.encode_schema(n) {
                    Some(t) => Expr::Val(Val::Text(Cow::Owned(t))),
                    None => Expr::Opaque(None, vec![]),
                },
                None => Expr::Val(Val::Int(as_bool(n, *q)?.into())),
            },
            Ast::Qualified(t, n) => {
                let ok = matches!(s.place, Place::Check | Place::PartialIndex) && t.eq_ignore_ascii_case(s.table);
                return if ok { column(n) } else { None };
            }
            Ast::Un(op, a) => match (op, self.literal(s.enc)) {
                (Un::Neg, Some(v)) => Expr::Val(v),
                _ => Expr::Un(*op, sub(a)?),
            },
            Ast::Bin(Bin::Cmp(_), a, b) if a.is_vector() || b.is_vector() => {
                return s.vectors(&[a, b]);
            }
            Ast::Between(v) if v.iter().any(Ast::is_vector) => return s.vectors(&[&v[0], &v[1], &v[2]]),
            Ast::Bin(Bin::Cmp(op), a, b) => {
                let a = sub(a)?;
                if let (Cmp::Is | Cmp::IsNot, Ast::Name(n, q)) = (op, b.without_hints())
                    && let (None, Some(want)) = (column(n), as_bool(n, *q))
                {
                    // Whether likely(TRUE) is the number 1 here depends on when SQLite looks at it.
                    let hinted = !matches!(b.without_collate(), Ast::Name(..));
                    return Some(match hinted {
                        true => Expr::Opaque(None, vec![*a]),
                        false => Expr::Truth(a, want, *op == Cmp::IsNot),
                    });
                }
                let b = sub(b)?;
                let rule = s.rule(&a, &b);
                Expr::Cmp(*op, a, b, rule)
            }
            Ast::Bin(op, a, b) => Expr::Bin(*op, sub(a)?, sub(b)?),
            Ast::IsNull(a) => Expr::IsNull(sub(a)?),
            Ast::Between(v) => {
                let [x, lo, hi] = &**v;
                let v = [x.resolve(s)?, lo.resolve(s)?, hi.resolve(s)?];
                let (lo, hi) = (s.rule(&v[0], &v[1]), s.rule(&v[0], &v[2]));
                Expr::Between(Box::new(v), lo, hi)
            }
            Ast::In(a, list) => {
                let a = sub(a)?;
                let list: Option<Vec<_>> = list.iter().map(|x| x.resolve(s)).collect();
                // Only the left side matters here.
                let rule = Rule { aff: s.affinity(&a), coll: s.coll(&a).unwrap_or(Coll::Binary) };
                Expr::In(a, list?, rule)
            }
            Ast::Case(base, arms, other) => {
                let base = base.as_ref().map(|b| sub(b)).map_or(Some(None), |b| b.map(Some))?;
                let mut out = vec![];
                for (w, t) in arms {
                    let w = w.resolve(s)?;
                    let rule = s.rule(base.as_deref().unwrap_or(&w), &w);
                    out.push((w, t.resolve(s)?, rule));
                }
                let other = other.as_ref().map(|b| sub(b)).map_or(Some(None), |b| b.map(Some))?;
                Expr::Case(base, out, other)
            }
            Ast::Cast(a, ty) => Expr::Cast(sub(a)?, Affinity::of_type(ty)),
            Ast::Collate(a, c) => Expr::Collate(sub(a)?, Coll::from_name(c)),
            Ast::Call(name, args, special) => {
                let list: Option<Vec<_>> = args.iter().map(|x| x.resolve(s)).collect();
                let mut list = list?;
                match call_allowed(name, args.len(), s.place) {
                    _ if *special != Extra::None => return None,
                    None => return Some(Expr::Opaque(Some(name.to_ascii_lowercase()), list)),
                    Some(false) => return None,
                    _ => {}
                }
                let coll = list.iter().find_map(|a| s.coll(a)).unwrap_or(Coll::Binary);
                let f = match name.to_ascii_lowercase().as_str() {
                    "coalesce" | "ifnull" => Func::Coalesce,
                    "nullif" => Func::NullIf,
                    "lower" => Func::Lower,
                    "upper" => Func::Upper,
                    "length" => Func::Length,
                    "abs" => Func::Abs,
                    "substr" | "substring" => Func::Substr,
                    "typeof" => Func::TypeOf,
                    "like" => Func::Like,
                    "glob" => Func::Glob,
                    "likelihood" => {
                        let ok = matches!(list.pop()?, Expr::Val(Val::Real(p)) if (0.0..=1.0).contains(&p));
                        return ok.then_some(Expr::Call(Func::Same, list, coll));
                    }
                    "likely" | "unlikely" => Func::Same,
                    "iif" | "if" => {
                        let other = if list.len() % 2 == 1 { list.pop().map(Box::new) } else { None };
                        let mut it = list.into_iter();
                        let mut arms = vec![];
                        while let (Some(w), Some(t)) = (it.next(), it.next()) {
                            let rule = s.rule(&w, &w);
                            arms.push((w, t, rule));
                        }
                        return Some(Expr::Case(None, arms, other));
                    }
                    "trim" => Func::Trim,
                    "ltrim" => Func::TrimStart,
                    "rtrim" => Func::TrimEnd,
                    "replace" => Func::Replace,
                    "instr" => Func::Instr,
                    "round" => Func::Round,
                    "min" => Func::Min,
                    "max" => Func::Max,
                    "hex" => Func::Hex,
                    "sign" => Func::Sign,
                    "json_valid" if list.len() == 1 => Func::JsonValid,
                    "json_extract" if list.len() == 2 => Func::JsonExtract,
                    "json" => Func::Json,
                    "json_type" => Func::JsonType,
                    "json_array_length" => Func::JsonArrayLength,
                    "date" => Func::Date,
                    "time" => Func::Time,
                    "datetime" => Func::DateTime,
                    "julianday" => Func::JulianDay,
                    "unixepoch" => Func::UnixEpoch,
                    "strftime" => Func::StrFTime,
                    "unicode" => Func::Unicode,
                    "char" => Func::Char,
                    "quote" => Func::Quote,
                    "printf" | "format" => Func::Format,
                    "concat" => Func::Concat,
                    "concat_ws" => Func::ConcatWs,
                    "octet_length" => Func::OctetLength,
                    "unhex" => Func::Unhex,
                    "zeroblob" => Func::ZeroBlob,
                    "ceil" | "ceiling" => Func::Ceil,
                    "floor" => Func::Floor,
                    "trunc" => Func::Trunc,
                    "sqrt" => Func::Sqrt,
                    "mod" => Func::Mod,
                    "pi" => Func::Pi,
                    "->>" => Func::JsonValue,
                    "->" => Func::JsonPart,
                    f if f.starts_with("json") || RAISING.split(' ').any(|r| r == f) => Func::Raises,
                    _ => return Some(Expr::Opaque(None, list)),
                };
                Expr::Call(f, list, coll)
            }
        })
    }

    fn is_vector(&self) -> bool {
        matches!(self, Ast::Vector(_))
    }

    /// Whether SQLite remembers that a function is called in there, which it forgets at some places.
    fn calls(&self) -> bool {
        match self {
            Ast::Call(..) | Ast::Now => true,
            Ast::Collate(..) => false,
            a => a.children().iter().any(|c| c.calls()),
        }
    }

    fn is_value(&self) -> bool {
        match self {
            Ast::Un(Un::Plus | Un::Neg, a) => a.is_value(),
            a => matches!(a, Ast::Num(_) | Ast::Str(_) | Ast::Blob(_)),
        }
    }

    /// While parsing, SQLite replaces some expressions by 0 or 1, and never looks into them again.
    fn folded(&self) -> Option<Ast> {
        let zero = |a: &Ast| matches!(a, Ast::Num(n) if matches!(number(n, false), Some(Val::Int(0))));
        let value = match self {
            Ast::Bin(Bin::And, a, b) if (zero(a) || zero(b)) && !a.calls() && !b.calls() => false,
            Ast::In(a, list) if list.is_empty() && !a.calls() => false,
            Ast::IsNull(a) if a.is_value() => false,
            Ast::Bin(Bin::Cmp(op @ (Cmp::Is | Cmp::IsNot)), a, b) if **b == Ast::Null && a.is_value() => {
                *op == Cmp::IsNot
            }
            // Only called for NOT NULL and NOT IN, not for NOT at the beginning.
            Ast::Un(Un::Not, a) if matches!(**a, Ast::IsNull(_) | Ast::In(..)) => {
                return a.folded().map(|_| Ast::Num("1".into()));
            }
            _ => return None,
        };
        Some(Ast::Num(u8::from(value).to_string()))
    }

    /// What a column holds in rows that are older than the column: its default, but only if that is
    /// as simple as SQLite wants it there. `None` means that it is not, and the value is NULL.
    pub fn default_value(&self, aff: Affinity, enc: Encoding) -> Result<Option<Val<'static>>, Unsure> {
        let v = match self {
            Ast::Un(Un::Plus, a) => return a.default_value(aff, enc),
            Ast::Cast(a, to) => match a.default_value(Affinity::Blob, enc)? {
                Some(v) => cast(v, Affinity::of_type(to), enc)?,
                None => return Ok(None),
            },
            Ast::Num(n) => match number(n, false) {
                Some(v) if !(matches!(v, Val::Real(_)) && is_integer(n)) => v,
                None if !is_integer(n) => return Err(Unsure),
                // Too large, so it remains a text at first.
                _ => return whole(n, aff, enc).map(Some),
            },
            Ast::Un(Un::Neg, a) => match &**a {
                Ast::Num(n) if is_integer(n) && !is_hex(n) => return whole(&format!("-{n}"), aff, enc).map(Some),
                Ast::Num(n) if !is_hex(n) => number(n, true).ok_or(Unsure)?,
                a => match a.default_value(aff, enc)? {
                    Some(v) => match cast(v, Affinity::Numeric, enc)? {
                        Val::Int(i) => i.checked_neg().map_or(Val::Real(-(i as f64)), Val::Int),
                        Val::Real(r) => Val::Real(-r),
                        v => v,
                    },
                    None => return Ok(None),
                },
            },
            Ast::Str(_) => self.literal(enc).ok_or(Unsure)?,
            a => match a.literal(enc) {
                Some(v) => v,
                None => return Ok(None),
            },
        };
        apply_affinity(v, aff, enc).map(|v| Some(v.into_owned()))
    }

    fn without_collate(&self) -> &Ast {
        match self {
            Ast::Collate(a, _) => a.without_collate(),
            a => a,
        }
    }

    /// Strips COLLATE and likely().
    fn without_hints(&self) -> &Ast {
        match self {
            Ast::Collate(a, _) => a.without_hints(),
            Ast::Call(f, args, _)
                if [("likely", 1), ("unlikely", 1), ("likelihood", 2)]
                    .iter()
                    .any(|(w, n)| f.eq_ignore_ascii_case(w) && args.len() == *n) =>
            {
                args[0].without_hints()
            }
            a => a,
        }
    }

    /// Whether this is a string below more than one COLLATE. For SQLite, that is no name of a column.
    pub fn is_hidden_string(&self) -> bool {
        matches!(self, Ast::Collate(a, _) if matches!(**a, Ast::Collate(..)) && matches!(a.key_part().0, Ast::Str(_)))
    }

    /// Strips COLLATE; an index on what remains is a column if this is just a name.
    pub fn key_part(&self) -> (&Ast, Option<&str>) {
        let mut a = self;
        let mut outer = None;
        while let Ast::Collate(inner, c) = a {
            outer = outer.or(Some(c.as_str()));
            a = inner;
        }
        (a, outer)
    }
}

/// Stands for a collation that depends on what is inside an expression.
const DUG_OUT: &str = "";
/// Stands for the name of a function where a row value is no row value any more.
const ROW_VALUE: &str = "";

/// For what depends on no row.
pub struct NoRow;

impl Row for NoRow {
    fn col(&self, _: usize) -> Result<Val<'_>, Unsure> {
        Err(Unsure)
    }
    fn rowid(&self) -> Val<'_> {
        Val::Null
    }
}

pub fn is_rowid(name: &str) -> bool {
    ["rowid", "oid", "_rowid_"].iter().any(|r| name.eq_ignore_ascii_case(r))
}

impl Scope<'_> {
    /// Comparisons of row values are only checked for syntax.
    fn vectors(&self, all: &[&Ast]) -> Option<Expr> {
        let mut width = None;
        let mut parts = vec![];
        for a in all {
            let Ast::Vector(v) = a else { return None };
            if *width.get_or_insert(v.len()) != v.len() {
                return None;
            }
            for x in v {
                parts.push(x.resolve(self)?);
            }
        }
        Some(Expr::Opaque(None, parts))
    }

    fn affinity(&self, e: &Expr) -> Option<Affinity> {
        match e {
            Expr::Col(c) => Some(self.cols[*c].affinity),
            Expr::Rowid => Some(Affinity::Integer),
            Expr::Cast(_, a) => Some(*a),
            Expr::Collate(e, _) => self.affinity(e),
            _ => None,
        }
    }

    fn coll(&self, e: &Expr) -> Option<Coll> {
        match e {
            Expr::Col(c) => Some(self.cols[*c].coll.clone()),
            Expr::Cast(e, _) | Expr::Un(Un::Plus, e) => self.coll(e),
            Expr::Collate(_, c) => Some(c.clone()),
            // SQLite digs for it with rules of its own.
            e if e.has_collate() => Some(Coll::Unknown(DUG_OUT.into())),
            _ => None,
        }
    }

    fn rule(&self, a: &Expr, b: &Expr) -> Rule {
        let aff = match (self.affinity(a), self.affinity(b)) {
            (Some(x), Some(y)) if x.is_numeric() || y.is_numeric() => Some(Affinity::Numeric),
            (Some(_), Some(_)) => None,
            (x, y) => x.or(y),
        };
        let first = if !a.has_collate() && b.has_collate() { (b, a) } else { (a, b) };
        let coll = self.coll(first.0).or_else(|| self.coll(first.1)).unwrap_or(Coll::Binary);
        Rule { aff, coll }
    }
}

/// Provides the columns of a row.
pub trait Row {
    fn col(&self, c: usize) -> Result<Val<'_>, Unsure>;
    fn rowid(&self) -> Val<'_>;
}

fn int(b: Option<bool>) -> Val<'static> {
    b.map_or(Val::Null, |b| Val::Int(b.into()))
}

fn skip_spaces(t: &[u8]) -> &[u8] {
    &t[t.iter().take_while(|c| b" \t\n\x0b\x0c\r".contains(c)).count()..]
}

/// Whether text could mean infinity, which only new versions of SQLite know, and only in some places.
/// In UTF-16, some characters end it.
pub fn is_inf(t: &[u8]) -> bool {
    let t = skip_spaces(t);
    let t = t.strip_prefix(b"+").or(t.strip_prefix(b"-")).unwrap_or(t);
    let (word, rest) = t.split_at(t.len().min(3));
    word.eq_ignore_ascii_case(b"inf") && rest.first().is_none_or(|c| *c == 0 || !c.is_ascii())
}

/// The number that a value counts as in arithmetic.
pub fn numeric<'a>(v: Val<'a>, enc: Encoding) -> Result<Val<'a>, Unsure> {
    let (Val::Text(t) | Val::Blob(t)) = &v else { return Ok(v) };
    // Text that is not entirely a number has a value too, but versions of SQLite disagree on it.
    let t = enc.decode(t);
    if is_inf(&t) {
        return Err(Unsure);
    }
    if !skip_spaces(&t).first().is_some_and(|c| b"+-.0123456789".contains(c)) {
        return Ok(Val::Int(0));
    }
    let s = std::str::from_utf8(&t).map_err(|_| Unsure)?;
    let n = text_to_number(&t).filter(|_| portable_decimal(s)).ok_or(Unsure)?;
    Ok(match n {
        Val::Int(0) if s.contains(['.', 'e', 'E']) && s.trim().starts_with('-') => Val::Real(-0.0),
        Val::Int(i) if s.contains(['.', 'e', 'E']) => Val::Real(i as f64),
        n => n,
    })
}

/// For text columns numbers become text, for numeric ones text becomes a number if it is one.
pub fn apply_affinity<'a>(v: Val<'a>, a: Affinity, enc: Encoding) -> Result<Val<'a>, Unsure> {
    Ok(match v {
        Val::Text(t) if a.is_numeric() => {
            let s = enc.decode(&t);
            match text_to_number(&s) {
                // Negative zero stays a floating point number, but -0 is an integer.
                Some(Val::Int(0)) if s.contains(&b'-') && s.iter().any(|c| b".eE".contains(c)) => Val::Real(-0.0),
                Some(n) if portable_decimal(&String::from_utf8_lossy(&s)) => n,
                Some(_) => return Err(Unsure),
                None if s.contains(&0) => return Err(Unsure),
                None => Val::Text(t),
            }
        }
        Val::Int(i) if a == Affinity::Text => Val::Text(Cow::Owned(enc.encode(&i.to_string()))),
        // SQLite's way to print floats is not reproduced here.
        Val::Real(_) if a == Affinity::Text => return Err(Unsure),
        Val::Real(r) if a.is_numeric() && r == 0.0 && r.is_sign_negative() => Val::Real(r),
        Val::Real(r) if a.is_numeric() => real_as_int(r).map_or(Val::Real(r), Val::Int),
        v => v,
    })
}

fn truth(v: &Val, enc: Encoding) -> Result<Option<bool>, Unsure> {
    let n = match numeric(v.borrow(), enc) {
        Err(Unsure) => return prefix_truth(v, enc).map(Some),
        Ok(n) => n,
    };
    Ok(match n {
        Val::Null => None,
        Val::Int(i) => Some(i != 0),
        Val::Real(r) => Some(r != 0.0),
        _ => return Err(Unsure),
    })
}

/// For text that only starts with a number, or has too many digits: is that number other than 0?
fn prefix_truth(v: &Val, enc: Encoding) -> Result<bool, Unsure> {
    let (Val::Text(t) | Val::Blob(t)) = v else { return Err(Unsure) };
    let t = enc.decode(t);
    if is_inf(&t) {
        return Err(Unsure);
    }
    let mut it = skip_spaces(&t).iter().peekable();
    it.next_if(|c| b"+-".contains(c));
    let mut other = false;
    while let Some(c) = it.next_if(|c| c.is_ascii_digit()) {
        other |= *c != b'0';
    }
    if it.next_if(|c| **c == b'.').is_some() {
        while let Some(c) = it.next_if(|c| c.is_ascii_digit()) {
            other |= *c != b'0';
        }
    }
    // An exponent can turn it into 0.
    if other && it.next().is_some_and(|c| b"eE".contains(c)) { Err(Unsure) } else { Ok(other) }
}

impl Rule {
    fn test(&self, op: Cmp, a: &Val, b: &Val, enc: Encoding) -> Result<Option<bool>, Unsure> {
        if a.is_null() || b.is_null() {
            return Ok(match op {
                Cmp::Is => Some(a.is_null() == b.is_null()),
                Cmp::IsNot => Some(a.is_null() != b.is_null()),
                _ => None,
            });
        }
        let is_text = |v: &Val| matches!(v, Val::Text(_));
        let conv = |v: &Val<'_>| -> Result<Val<'static>, Unsure> { apply(v, self.aff, enc) };
        let convert = match self.aff {
            Some(Affinity::Blob) | None => false,
            Some(_) => is_text(a) || is_text(b),
        };
        let o = if convert { compare(&conv(a)?, &conv(b)?, &self.coll, enc) } else { compare(a, b, &self.coll, enc) };
        let o = o.ok_or(Unsure)?;
        Ok(Some(match op {
            Cmp::Eq | Cmp::Is => o == Ordering::Equal,
            Cmp::Ne | Cmp::IsNot => o != Ordering::Equal,
            Cmp::Lt => o == Ordering::Less,
            Cmp::Le => o != Ordering::Greater,
            Cmp::Gt => o == Ordering::Greater,
            Cmp::Ge => o != Ordering::Less,
        }))
    }
}

pub fn apply(v: &Val, a: Option<Affinity>, enc: Encoding) -> Result<Val<'static>, Unsure> {
    apply_affinity(v.borrow(), a.unwrap_or(Affinity::Blob), enc).map(Val::into_owned)
}

impl Expr {
    fn children(&self) -> Vec<&Expr> {
        match self {
            Expr::Val(_) | Expr::Col(_) | Expr::Rowid => vec![],
            Expr::Opaque(_, parts) => parts.iter().collect(),
            Expr::Un(_, a) | Expr::Truth(a, ..) | Expr::IsNull(a) | Expr::Cast(a, _) | Expr::Collate(a, _) => vec![a],
            Expr::Bin(_, a, b) | Expr::Cmp(_, a, b, _) => vec![a, b],
            Expr::Between(v, ..) => v.iter().collect(),
            Expr::In(a, v, _) => std::iter::once(&**a).chain(v).collect(),
            Expr::Case(b, arms, e) => {
                b.iter().chain(e).map(|x| &**x).chain(arms.iter().flat_map(|(w, t, _)| [w, t])).collect()
            }
            Expr::Call(_, args, _) => args.iter().collect(),
        }
    }

    fn any(&self, f: &dyn Fn(&Expr) -> bool) -> bool {
        f(self) || self.children().iter().any(|c| c.any(f))
    }

    /// Whether SQLite could stop with an error instead of a value.
    pub fn may_fail(&self) -> bool {
        use Func::{Abs, Char, Concat, ConcatWs, Format, Glob, Hex, Like, Quote, Raises, Replace, ZeroBlob};
        use Func::{Date, DateTime, JulianDay, StrFTime, Time, UnixEpoch};
        use Func::{Json, JsonArrayLength, JsonExtract, JsonPart, JsonType, JsonValue};
        match self {
            Expr::Opaque(Some(_), _) | Expr::Call(Abs | Glob | Like | Raises, ..) => true,
            // For what is too long, or no JSON.
            Expr::Call(Char | Concat | ConcatWs | Format | Hex | Quote | Replace | ZeroBlob, ..) => true,
            Expr::Call(Json | JsonArrayLength | JsonExtract | JsonPart | JsonType | JsonValue, ..) => true,
            // For the current time and the time zone.
            Expr::Call(Date | DateTime | JulianDay | StrFTime | Time | UnixEpoch, ..) => true,
            // The most common ones, as this is asked for every row.
            Expr::Val(_) | Expr::Col(_) => false,
            Expr::Un(_, a) | Expr::IsNull(a) => a.may_fail(),
            Expr::Bin(_, a, b) | Expr::Cmp(_, a, b, _) => a.may_fail() || b.may_fail(),
            e => e.children().into_iter().any(Expr::may_fail),
        }
    }

    /// Whether SQLite could fail with this even if no row gets that far: it refuses to prepare it, or
    /// computes what is constant beforehand.
    pub fn always_fails(&self, enc: Encoding) -> bool {
        let varies = |e: &Expr| matches!(e, Expr::Col(_) | Expr::Rowid);
        self.any(&|e| e.may_fail() && !e.any(&varies) && e.eval(&NoRow, enc).is_err())
    }

    /// Whether there is a row value where SQLite wants a single one. It only refuses that when it is about to use it.
    pub fn misuses_rows(&self) -> bool {
        self.any(&|e| matches!(e, Expr::Opaque(Some(f), _) if f == ROW_VALUE))
    }

    /// The height of the tree, and how many nodes it has.
    pub fn extent(&self) -> (usize, usize) {
        self.children().iter().map(|c| c.extent()).fold((1, 1), |(h, n), (a, b)| (h.max(a + 1), n + b))
    }

    fn has_collate(&self) -> bool {
        self.any(&|e| matches!(e, Expr::Collate(..)))
    }

    /// False if some part is never computed.
    pub fn is_certain(&self, col_ok: &dyn Fn(usize) -> bool) -> bool {
        !self.any(&|e| match e {
            Expr::Opaque(..) | Expr::Call(Func::Raises, ..) => true,
            Expr::Col(c) => !col_ok(*c),
            e => e.collations().iter().any(|c| matches!(c, Coll::Unknown(_))),
        })
    }

    /// The collations this node compares with.
    fn collations(&self) -> Vec<&Coll> {
        match self {
            Expr::Cmp(.., r) | Expr::In(.., r) => vec![&r.coll],
            Expr::Between(_, a, b) => vec![&a.coll, &b.coll],
            Expr::Case(Some(_), arms, _) => arms.iter().map(|(_, _, r)| &r.coll).collect(),
            Expr::Call(Func::NullIf | Func::Min | Func::Max, _, c) => vec![c],
            _ => vec![],
        }
    }

    /// The name of a collation that SQLite does not have.
    pub fn unknown_collation(&self) -> Option<&str> {
        let own = self.collations().into_iter().find_map(|c| match c {
            Coll::Unknown(n) if n != DUG_OUT => Some(n.as_str()),
            _ => None,
        });
        own.or_else(|| self.children().into_iter().find_map(Expr::unknown_collation))
    }

    pub fn unknown_function(&self) -> Option<&str> {
        match self {
            Expr::Opaque(Some(f), _) if f != ROW_VALUE => Some(f),
            e => e.children().into_iter().find_map(Expr::unknown_function),
        }
    }

    /// Whether a build of SQLite with ICU could get another result, as it knows the case of all letters.
    pub fn folds_case(&self) -> bool {
        self.any(&|e| matches!(e, Expr::Call(Func::Lower | Func::Upper | Func::Like, ..)))
    }

    pub fn columns(&self, out: &mut Vec<usize>) {
        if let Expr::Col(c) = self {
            out.push(*c);
        }
        self.children().iter().for_each(|e| e.columns(out));
    }

    /// As a condition: `Ok(None)` is SQL NULL.
    pub fn test(&self, row: &dyn Row, enc: Encoding) -> Result<Option<bool>, Unsure> {
        truth(&self.eval(row, enc)?, enc)
    }

    pub fn eval<'v>(&'v self, row: &'v dyn Row, enc: Encoding) -> Result<Val<'v>, Unsure> {
        Ok(match self {
            Expr::Val(v) => v.borrow(),
            Expr::Opaque(..) | Expr::Call(Func::Raises, ..) => return Err(Unsure),
            Expr::Col(c) => row.col(*c)?,
            Expr::Rowid => row.rowid(),
            Expr::Collate(e, _) | Expr::Un(Un::Plus, e) => e.eval(row, enc)?,
            Expr::Un(Un::Not, e) => int(e.test(row, enc)?.map(|b| !b)),
            Expr::Un(Un::Neg, e) => arith(Bin::Sub, Val::Int(0), e.eval(row, enc)?, enc)?,
            Expr::Un(Un::BitNot, e) => match e.eval(row, enc)? {
                Val::Null => Val::Null,
                v => Val::Int(!integer(v, enc)?),
            },
            Expr::Bin(op @ (Bin::And | Bin::Or), a, b) => {
                // One side can settle the result, even if the other is uncertain.
                let stop = *op == Bin::Or;
                let first = a.test(row, enc);
                if first == Ok(Some(stop)) && !b.may_fail() {
                    return Ok(int(Some(stop)));
                }
                match (first, b.test(row, enc)) {
                    // Unless SQLite gives up with an error before it gets there.
                    (Err(Unsure), Ok(_)) if a.may_fail() => return Err(Unsure),
                    (Ok(_), Err(Unsure)) => return Err(Unsure),
                    (Ok(Some(a)), _) if a == stop => int(Some(stop)),
                    (_, Ok(Some(b))) if b == stop => int(Some(stop)),
                    (Ok(Some(_)), Ok(Some(_))) => int(Some(!stop)),
                    (Ok(_), Ok(_)) => Val::Null,
                    _ => return Err(Unsure),
                }
            }
            Expr::Bin(op, a, b) => arith(*op, a.eval(row, enc)?, b.eval(row, enc)?, enc)?,
            Expr::Cmp(op, a, b, rule) => int(rule.test(*op, &a.eval(row, enc)?, &b.eval(row, enc)?, enc)?),
            Expr::Truth(e, want, not) => int(Some((e.test(row, enc)? == Some(*want)) != *not)),
            Expr::IsNull(e) => int(Some(e.eval(row, enc)?.is_null())),
            Expr::Between(v, lo, hi) => {
                let x = v[0].eval(row, enc)?;
                let a = lo.test(Cmp::Ge, &x, &v[1].eval(row, enc)?, enc)?;
                let b = hi.test(Cmp::Le, &x, &v[2].eval(row, enc)?, enc)?;
                int(match (a, b) {
                    (Some(false), _) | (_, Some(false)) => Some(false),
                    (Some(true), Some(true)) => Some(true),
                    _ => None,
                })
            }
            Expr::In(a, list, rule) => {
                let x = a.eval(row, enc)?;
                let mut res = Some(false);
                for (i, y) in list.iter().enumerate() {
                    match rule.test(Cmp::Eq, &x, &y.eval(row, enc)?, enc)? {
                        // SQLite may compute the rest nevertheless.
                        Some(true) if list[i + 1..].iter().any(Expr::may_fail) => return Err(Unsure),
                        Some(true) => return Ok(int(Some(true))),
                        None => res = None,
                        _ => {}
                    }
                }
                int(res)
            }
            Expr::Case(base, arms, other) => {
                let base = base.as_ref().map(|b| b.eval(row, enc)).transpose()?;
                for (when, then, rule) in arms {
                    let hit = match &base {
                        Some(b) => rule.test(Cmp::Eq, b, &when.eval(row, enc)?, enc)?,
                        None => when.test(row, enc)?,
                    };
                    if hit == Some(true) {
                        return then.eval(row, enc);
                    }
                }
                return other.as_ref().map_or(Ok(Val::Null), |e| e.eval(row, enc));
            }
            Expr::Cast(e, to) => cast(e.eval(row, enc)?, *to, enc)?,
            Expr::Call(Func::Coalesce, args, _) => {
                for a in args {
                    let v = a.eval(row, enc)?;
                    if !v.is_null() {
                        return Ok(v);
                    }
                }
                Val::Null
            }
            Expr::Call(Func::NullIf, args, coll) => {
                let (a, b) = (args[0].eval(row, enc)?, args[1].eval(row, enc)?);
                let same = compare(&a, &b, coll, enc).ok_or(Unsure)? == Ordering::Equal;
                if same { Val::Null } else { a }
            }
            Expr::Call(f @ (Func::Substr | Func::Like | Func::Glob), args, _) => {
                let args: Result<Vec<_>, _> = args.iter().map(|a| a.eval(row, enc)).collect();
                if *f == Func::Substr { substr(&args?, enc)? } else { matches(*f, &args?, enc)? }
            }
            Expr::Call(Func::Same, args, _) => args[0].eval(row, enc)?,
            Expr::Call(f @ (Func::Lower | Func::Upper | Func::Length | Func::Abs | Func::TypeOf), args, _) => {
                call(*f, args[0].eval(row, enc)?, enc)?
            }
            Expr::Call(f, args, coll) => {
                let args: Result<Vec<_>, _> = args.iter().map(|a| a.eval(row, enc)).collect();
                func::call(*f, &args?, coll, enc)?
            }
        })
    }
}

fn call(f: Func, v: Val, enc: Encoding) -> Result<Val<'static>, Unsure> {
    let text = |s: &str| Val::Text(Cow::Owned(enc.encode(s)));
    if f == Func::TypeOf {
        return Ok(text(match v {
            Val::Null => "null",
            Val::Int(_) => "integer",
            Val::Real(_) => "real",
            Val::Text(_) => "text",
            Val::Blob(_) => "blob",
        }));
    }
    Ok(match (f, apply(&v, (f != Func::Abs).then_some(Affinity::Text), enc)?) {
        (_, Val::Null) => Val::Null,
        (Func::Lower | Func::Upper, Val::Text(t) | Val::Blob(t)) if enc == Encoding::Utf8 => {
            Val::Text(Cow::Owned(if f == Func::Lower { t.to_ascii_lowercase() } else { t.to_ascii_uppercase() }))
        }
        (Func::Lower | Func::Upper, Val::Text(t)) => {
            let t = enc.decode(&t);
            let t = std::str::from_utf8(&t).map_err(|_| Unsure)?;
            let t = if f == Func::Lower { t.to_ascii_lowercase() } else { t.to_ascii_uppercase() };
            Val::Text(Cow::Owned(enc.encode_result(&t).ok_or(Unsure)?))
        }
        (Func::Length, Val::Text(t)) => {
            let t = enc.decode(&t);
            let s = std::str::from_utf8(&t).map_err(|_| Unsure)?;
            Val::Int(s.chars().take_while(|&c| c != '\0').count() as i64)
        }
        (Func::Length, Val::Blob(b)) => Val::Int(b.len() as i64),
        (Func::Abs, Val::Int(i)) => Val::Int(i.checked_abs().ok_or(Unsure)?),
        (Func::Abs, Val::Real(r)) => Val::Real(r.abs()),
        _ => return Err(Unsure),
    })
}

fn matches(f: Func, args: &[Val], enc: Encoding) -> Result<Val<'static>, Unsure> {
    if args.iter().any(Val::is_null) {
        // A wrong escape character may be an error even so.
        return if args.len() == 3 { Err(Unsure) } else { Ok(Val::Null) };
    }
    let mut text = vec![];
    for a in args {
        // Some builds never match blobs.
        text.push(func::plain(a, enc)?);
    }
    let escape = match text.get(2).map(|t| (t.chars().next(), t.chars().count())) {
        None => None,
        Some((e, 1)) => e,
        _ => return Err(Unsure),
    };
    // The length of patterns is limited.
    if text[0].len() > 1000 {
        return Err(Unsure);
    }
    Ok(int(Some(if f == Func::Like { like::like(&text[0], &text[1], escape) } else { like::glob(&text[0], &text[1]) })))
}

fn substr(args: &[Val], enc: Encoding) -> Result<Val<'static>, Unsure> {
    if args.iter().any(Val::is_null) {
        return Ok(Val::Null);
    }
    // Up to 3.46, only the lower 32 bits counted.
    let limit = |v: Option<&Val>| match v {
        None => Ok(i64::from(i32::MAX)),
        Some(Val::Int(i)) if i32::try_from(*i).is_ok() => Ok(*i),
        _ => Err(Unsure),
    };
    // Some builds count from 0 as if it were 1.
    let (mut from, mut n) = (limit(args.get(1))?, limit(args.get(2))?);
    if from == 0 {
        return Err(Unsure);
    }
    let text = match &args[0] {
        Val::Blob(_) => None,
        v => match apply(v, Some(Affinity::Text), enc)? {
            Val::Text(t) => Some(String::from_utf8(enc.decode(&t).into_owned()).map_err(|_| Unsure)?),
            _ => return Err(Unsure),
        },
    };
    if text.as_ref().is_some_and(|t| t.contains('\0')) {
        return Err(Unsure);
    }
    let len = match (&args[0], &text) {
        // Up to 3.50, this was NULL.
        (Val::Blob(b), _) if b.is_empty() => return Err(Unsure),
        (Val::Blob(b), _) => b.len(),
        (_, t) => t.as_ref().map_or(0, |t| t.chars().count()),
    };
    if from < 0 {
        from = from.saturating_add(len as i64);
        if from < 0 {
            if n < 0 {
                n = 0;
            } else if args.len() == 3 {
                n = n.saturating_add(from);
            }
            from = 0;
        }
    } else {
        from -= 1;
    }
    if n < 0 {
        n = if n < -from { from } else { -n };
        from -= n;
    }
    let (from, n) = (from as usize, n as usize);
    Ok(match (text, &args[0]) {
        (Some(t), _) => {
            let part: String = t.chars().skip(from).take(n).collect();
            Val::Text(Cow::Owned(enc.encode_result(&part).ok_or(Unsure)?))
        }
        (_, Val::Blob(b)) => Val::Blob(Cow::Owned(b.iter().skip(from).take(n).copied().collect())),
        _ => return Err(Unsure),
    })
}

fn cast<'a>(v: Val<'a>, to: Affinity, enc: Encoding) -> Result<Val<'a>, Unsure> {
    Ok(match (v, to) {
        (Val::Null, _) => Val::Null,
        // Half a character at the end is dropped by some versions of SQLite only.
        (Val::Blob(t) | Val::Text(t), Affinity::Text) if enc != Encoding::Utf8 && t.len() % 2 == 1 => {
            return Err(Unsure);
        }
        (Val::Text(t) | Val::Blob(t), Affinity::Text) => Val::Text(t),
        (Val::Text(t) | Val::Blob(t), Affinity::Blob) => Val::Blob(t),
        (v, Affinity::Text) => apply(&v, Some(Affinity::Text), enc)?,
        (v, Affinity::Blob) => match apply(&v, Some(Affinity::Text), enc)? {
            Val::Text(t) => Val::Blob(t),
            _ => return Err(Unsure),
        },
        (v @ (Val::Int(_) | Val::Real(_)), Affinity::Numeric) => v,
        (v @ Val::Int(_), Affinity::Integer) => v,
        (Val::Real(r), Affinity::Integer) => Val::Int(r as i64),
        (Val::Int(i), Affinity::Real) => Val::Real(i as f64),
        (v @ Val::Real(_), Affinity::Real) => v,
        (v, to) => {
            let minus = matches!(&v, Val::Text(t) | Val::Blob(t) if skip_spaces(&enc.decode(t)).starts_with(b"-"));
            match (leading(v, enc)?, to) {
                (v @ Val::Int(_), Affinity::Integer | Affinity::Numeric) => v,
                (Val::Int(0), _) if minus => Val::Real(-0.0),
                (Val::Int(i), _) => Val::Real(i as f64),
                (v @ Val::Real(_), Affinity::Real) => v,
                _ => return Err(Unsure),
            }
        }
    })
}

/// Like [`numeric`], but also takes the number that some text only starts with. Older versions of
/// SQLite disagree on whether that is an integer, so it is not good for division.
fn leading<'a>(v: Val<'a>, enc: Encoding) -> Result<Val<'a>, Unsure> {
    if let Ok(n) = numeric(v.borrow(), enc) {
        return Ok(n.into_owned());
    }
    let (Val::Text(t) | Val::Blob(t)) = &v else { return Err(Unsure) };
    let t = enc.decode(t);
    let t = skip_spaces(&t);
    // The end of the number, for some versions, but not of the text.
    if is_inf(t) || t.contains(&0) {
        return Err(Unsure);
    }
    let sign = usize::from(t.first().is_some_and(|c| b"+-".contains(c)));
    let end = sign + t[sign..].iter().take_while(|c| c.is_ascii_digit()).count();
    let digit = |i: usize| t.get(i).is_some_and(u8::is_ascii_digit);
    if end == sign && !(t.get(end) == Some(&b'.') && digit(end + 1)) {
        return Ok(Val::Int(0));
    }
    if end > 15 || t.get(end).is_none_or(|c| b".eE".contains(c)) {
        return Err(Unsure);
    }
    let n = std::str::from_utf8(&t[..end]).map_err(|_| Unsure)?;
    n.parse().map(Val::Int).map_err(|_| Unsure)
}

/// The integer that a value counts as in bit operations.
pub fn integer(v: Val, enc: Encoding) -> Result<i64, Unsure> {
    match v {
        Val::Int(i) => Ok(i),
        Val::Real(r) => Ok(r as i64),
        v => match leading(v, enc)? {
            Val::Int(i) => Ok(i),
            _ => Err(Unsure),
        },
    }
}

fn arith(op: Bin, a: Val, b: Val, enc: Encoding) -> Result<Val<'static>, Unsure> {
    if a.is_null() || b.is_null() {
        return Ok(Val::Null);
    }
    if op == Bin::Concat {
        let part = |v: Val| match v {
            // In UTF-16 databases a blob could split a character.
            Val::Blob(b) if enc == Encoding::Utf8 => Ok(b.into_owned()),
            Val::Blob(_) => Err(Unsure),
            v => match apply(&v, Some(Affinity::Text), enc)? {
                Val::Text(t) if enc == Encoding::Utf8 || t.len() % 2 == 0 => Ok(t.into_owned()),
                _ => Err(Unsure),
            },
        };
        let (mut s, b) = (part(a)?, part(b)?);
        // Columns that double each other's text would take all memory.
        if s.len() + b.len() > func::LONGEST {
            return Err(Unsure);
        }
        s.extend(b);
        return Ok(Val::Text(Cow::Owned(s)));
    }
    if matches!(op, Bin::BitAnd | Bin::BitOr | Bin::Shl | Bin::Shr) {
        let (a, b) = (integer(a, enc)?, integer(b, enc)?);
        return Ok(Val::Int(match op {
            Bin::BitAnd => a & b,
            Bin::BitOr => a | b,
            _ => {
                // A negative distance shifts the other way.
                let left = (op == Bin::Shl) == (b >= 0);
                match (left, b.unsigned_abs()) {
                    (true, n) if n < 64 => ((a as u64) << n) as i64,
                    (true, _) => 0,
                    (false, n) => a >> n.min(63),
                }
            }
        }));
    }
    // SQLite takes the integers for % from the text, where 1e1 is 1.
    let has_exponent = |v: &Val| match v {
        Val::Text(t) | Val::Blob(t) => {
            let t = enc.decode(t);
            let number = |c: &&u8| b"+-.0123456789".contains(c);
            let mut rest = skip_spaces(&t).iter().skip_while(number);
            skip_spaces(&t).first().is_some_and(|c| number(&c)) && rest.next().is_some_and(|c| b"eE".contains(c))
        }
        _ => false,
    };
    if op == Bin::Rem && (has_exponent(&a) || has_exponent(&b)) {
        return Err(Unsure);
    }
    let number = if op == Bin::Div { numeric } else { leading };
    let (a, b) = (number(a, enc)?, number(b, enc)?);
    if let (Val::Int(x), Val::Int(y)) = (&a, &b) {
        let r = match op {
            Bin::Add => x.checked_add(*y),
            Bin::Sub => x.checked_sub(*y),
            Bin::Mul => x.checked_mul(*y),
            _ if *y == 0 => return Ok(Val::Null),
            Bin::Div => x.checked_div(*y),
            _ => Some(x.wrapping_rem(*y)),
        };
        if let Some(r) = r {
            return Ok(Val::Int(r));
        }
    }
    let real = |v: &Val| match v {
        Val::Int(i) => *i as f64,
        Val::Real(r) => *r,
        _ => 0.0,
    };
    let (x, y) = (real(&a), real(&b));
    let r = match op {
        Bin::Add => x + y,
        Bin::Sub => x - y,
        Bin::Mul => x * y,
        Bin::Div if y != 0.0 => x / y,
        Bin::Rem => match (integer(a, enc)?, integer(b, enc)?) {
            (_, 0) => return Ok(Val::Null),
            (x, y) => x.wrapping_rem(y) as f64,
        },
        _ => return Ok(Val::Null),
    };
    Ok(if r.is_nan() { Val::Null } else { Val::Real(r) })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sql::tokenize;
    use rayon::prelude::*;
    use rusqlite::{Connection, types::ValueRef};

    fn ast(sql: &str) -> Option<Ast> {
        let t = tokenize(sql);
        let mut c = Cur::new(&t);
        Ast::parse(&mut c).filter(|_| c.end().is_some())
    }

    fn resolve(sql: &str, place: Place) -> Option<Expr> {
        let col = |n: &str, affinity| ColInfo { name: n.into(), affinity, coll: Coll::Binary };
        let cols = [col("i", Affinity::Integer), col("t", Affinity::Text), col("b", Affinity::Blob)];
        ast(sql)?.resolve(&Scope {
            table: "tab",
            cols: &cols,
            rowid: true,
            rowid_alias: None,
            place,
            enc: Encoding::Utf8,
        })
    }

    struct R;
    impl Row for R {
        fn col(&self, c: usize) -> Result<Val<'_>, Unsure> {
            Ok([Val::Int(5), Val::Text(Cow::Borrowed(b"abc")), Val::Null][c].borrow().into_owned())
        }
        fn rowid(&self) -> Val<'_> {
            Val::Int(9)
        }
    }

    #[test]
    fn precedence() {
        for (a, b) in [
            ("NOT i = 1 AND t", "(NOT (i = 1)) AND t"),
            ("i = 1 NOT NULL", "(i = 1) NOT NULL"),
            ("NOT i NOT NULL", "NOT (i NOT NULL)"),
            ("- i COLLATE x", "(-i) COLLATE x"),
            ("i BETWEEN 1 = 2 AND 3 AND 4", "(i BETWEEN (1 = 2) AND 3) AND 4"),
            ("i IS NOT t = b", "(i IS NOT t) = b"),
            ("i < 1 = t > 2", "(i < 1) = (t > 2)"),
            ("i + 1 * 2 || 3 << 4", "(i + (1 * (2 || 3))) << 4"),
            ("i - 1 - 2", "(i - 1) - 2"),
            ("i IN (1) + 2 = 3", "(i IN (1) + 2) = 3"),
            ("1 + NOT i = 2 OR 3", "(1 + (NOT (i = 2))) OR 3"),
            ("t LIKE 'a' ESCAPE 'b' AND i", "(t LIKE 'a' ESCAPE 'b') AND i"),
        ] {
            assert_eq!(ast(a), ast(b), "{a}");
        }
    }

    #[test]
    fn evaluates() {
        for (sql, want) in [
            ("i > 5 OR t = 'abc'", "1"),
            ("b IS NULL AND i NOT IN (1, 2)", "1"),
            ("NOT b = 1", "NULL"),
            ("i = '5' AND t = 5 IS NOT NULL", "1"),
            ("i BETWEEN 1 AND 5 AND t <> 'x'", "1"),
            ("CASE i WHEN 5 THEN upper(t) END || length(t)", "'ABC3'"),
            ("7 / 2 + 7 % -4 + (1 << 3) - ~1", "16"),
            ("9223372036854775807 + 1 > 0", "1"),
            ("i / 0", "NULL"),
            ("coalesce(b, nullif(i, 5), rowid)", "9"),
            ("i IS TRUE", "1"),
            ("CAST('12' AS INT) + i", "17"),
            ("tab.i + \"nope\"  IS NULL OR 1", "1"),
            ("t LIKE 'A_%' AND NOT t GLOB 'A*'", "1"),
        ] {
            let e = resolve(sql, Place::Check).expect(sql);
            assert_eq!(e.eval(&R, Encoding::Utf8).unwrap().display(Encoding::Utf8), want, "{sql}");
        }
        for sql in ["'1abc' / 1", "exp(i)", "1.5 || 'x'", "x'61' LIKE 'a%'"] {
            assert!(resolve(sql, Place::Check).expect(sql).eval(&R, Encoding::Utf8).is_err(), "{sql}");
        }
    }

    #[test]
    fn refuses_what_sqlite_refuses() {
        for sql in [
            "nope",
            "[nope]",
            "x.i",
            "i +",
            "+",
            "(i",
            "i)",
            "i t",
            "i COLLETE t",
            "lower()",
            "lower(i, t)",
            "count(i)",
            "?1",
            "(SELECT 1)",
            "i IN t",
            "EXISTS (SELECT 1)",
            "i BETWEEN 1",
            "CASE END",
            "i IS",
            "i NOT",
            "lower(i,)",
            "CAST(i)",
            "RAISE(IGNORE)",
            "(1, 2) = (1, 2, 3)",
            "(1, 2) = 3",
            "i NOT IS 5",
            "i NOT 5",
            "0x12345678901234567",
        ] {
            assert!(resolve(sql, Place::Check).is_none(), "{sql}");
        }
        for (sql, check, index) in [("random()", true, false), ("rowid", true, false), ("tab.i", true, false)] {
            assert_eq!(resolve(sql, Place::Check).is_some(), check);
            assert_eq!(resolve(sql, Place::IndexKey).is_some(), index);
        }
        assert_eq!(resolve("lower(custom(i))", Place::Check).unwrap().unknown_function(), Some("custom"));
        for sql in [
            "t = 'x' COLLATE mine",
            "CASE t COLLATE mine WHEN 'x' THEN 1 END",
            "t COLLATE mine IN ('x', 'y')",
            "t COLLATE mine BETWEEN 'x' AND 'y'",
            "t BETWEEN 'x' AND 'y' COLLATE mine",
            "nullif(t COLLATE mine, 'x')",
        ] {
            assert_eq!(resolve(sql, Place::Check).unwrap().unknown_collation(), Some("MINE"), "{sql}");
        }
    }

    struct Values<'a>(&'a [Val<'static>]);

    impl Row for Values<'_> {
        fn col(&self, c: usize) -> Result<Val<'_>, Unsure> {
            Ok(self.0[c].borrow())
        }
        fn rowid(&self) -> Val<'_> {
            self.0[COLS.len()].borrow()
        }
    }

    const COLS: [(&str, &str); 6] =
        [("i", "INTEGER"), ("t", "TEXT"), ("b", "BLOB"), ("r", "REAL"), ("n", "NUMERIC"), ("u", "TEXT COLLATE NOCASE")];
    const ATOMS: [&str; 47] = [
        "i",
        "t",
        "b",
        "r",
        "n",
        "u",
        "i",
        "t",
        "u",
        "rowid",
        "tab.n",
        "'tab'.t",
        "0",
        "1",
        "-1",
        "2",
        "7",
        "63",
        "64",
        "-64",
        "0.5",
        "-2.5",
        "1e3",
        "0x10",
        "1_000",
        "9223372036854775807",
        "-9223372036854775808",
        "9223372036854775808",
        "'abc'",
        "'ABC '",
        "''",
        "'12'",
        "' 7 '",
        "'1.5'",
        "'2.0'",
        "'12ab'",
        "'-0.0x'",
        "'+.e1'",
        "'.5.'",
        "'nope'",
        "x'616263'",
        "x''",
        "NULL",
        "true",
        "FALSE",
        "\"i\"",
        "\"none\"",
    ];

    /// Compares expressions with SQLite.
    struct Bench {
        c: Connection,
        info: Vec<ColInfo>,
        rows: Vec<Vec<Val<'static>>>,
        enc: Encoding,
        good: usize,
        bad: usize,
        sure: usize,
        unsure: usize,
        problems: Vec<String>,
    }

    impl Bench {
        fn new(enc: Encoding) -> Bench {
            let c = Connection::open_in_memory().unwrap();
            c.execute_batch(match enc {
                Encoding::Utf8 => "",
                Encoding::Utf16le => "PRAGMA encoding = 'UTF-16le'",
                Encoding::Utf16be => "PRAGMA encoding = 'UTF-16be'",
            })
            .unwrap();
            let cols: Vec<String> = COLS.iter().map(|(n, t)| format!("{n} {t}")).collect();
            c.execute_batch(&format!(
                "CREATE TABLE tab({}); INSERT INTO tab VALUES
                 (5, 'abc', x'616263', 5, 5, 'ABC'), (NULL, NULL, NULL, NULL, NULL, NULL), (-1, '12', 12, 0.5, 'x', 'abc  '),
                 (0, '', '', -2.5, 1.5, ''), (9223372036854775807, ' 7 ', '7', 1e300, 0, 'x')",
                cols.join(",")
            ))
            .unwrap();
            let info: Vec<ColInfo> = COLS
                .iter()
                .map(|(n, t)| ColInfo {
                    name: n.to_string(),
                    affinity: if *n == "b" { Affinity::Blob } else { Affinity::of_type(t) },
                    coll: if *n == "u" { Coll::NoCase } else { Coll::Binary },
                })
                .collect();
            let mut b = Bench { c, info, rows: vec![], enc, good: 0, bad: 0, sure: 0, unsure: 0, problems: vec![] };
            b.read_rows();
            b
        }

        fn read_rows(&mut self) {
            let mut q = self.c.prepare("SELECT *, rowid FROM tab ORDER BY rowid").unwrap();
            let read = |r: &rusqlite::Row| Ok((0..=COLS.len()).map(|i| own(r.get_ref_unwrap(i), self.enc)).collect());
            self.rows = q.query_map([], read).unwrap().map(Result::unwrap).collect();
        }

        /// Both must accept it or neither, and the values must be equal unless declared uncertain.
        fn check(&mut self, sql: &str) {
            let Bench { c, info, rows, enc, good, bad, sure, unsure, problems } = self;
            let enc = *enc;
            let scope = Scope { table: "tab", cols: info, rowid: true, rowid_alias: None, place: Place::Check, enc };
            // Each frame alone could be completed by the text itself.
            let theirs = c
                .prepare(&format!("SELECT ({sql}) FROM tab"))
                .and(c.prepare(&format!("SELECT CASE WHEN 1 THEN {sql} END FROM tab ORDER BY rowid")));
            let ours = resolve_in(sql, &scope);
            let (mut q, e) = match (theirs, ours) {
                (Err(_), None) => {
                    *bad += 1;
                    return;
                }
                (Ok(q), Some(e)) => (q, e),
                // Only valid as a value, not where conditions are allowed.
                (Ok(_), None)
                    if sql.contains("max")
                        || sql.contains("min")
                        || sql.contains("SELECT")
                        || matches!(ast(sql), Some(a) if rare(&a)) =>
                {
                    return;
                }
                (Err(e), Some(_)) if e.to_string().contains("no such function") => return,
                // Queries are refused for it, but not tables, which are compared elsewhere.
                (Err(e), Some(_)) if e.to_string().contains("row value misused") => return,
                // The name of the database only counts in queries.
                (Err(e), Some(_)) if e.to_string().contains(".tab.") => return,
                (t, o) => {
                    problems.push(format!("{sql}\n    SQLite: {:?}, here: {:?}", t.err(), o.is_some()));
                    return;
                }
            };
            *good += 1;
            let mut it = q.query([]).unwrap();
            for row in rows.iter() {
                let values = Values(row);
                // The sign of zero makes no difference anywhere.
                let show = |v: &Val| format!("{v:?}").replace("(-0.0)", "(0.0)");
                let ours = e.eval(&values, enc);
                let theirs = match it.next() {
                    Ok(Some(r)) => own(r.get_ref_unwrap(0), enc),
                    // Such as integer overflow in abs(); no further rows follow.
                    _ => {
                        if let Ok(v) = ours
                            && !sql.contains("->>")
                            && !sql.contains("like (")
                        {
                            problems.push(format!("{sql}\n    SQLite fails, here {v:?}"));
                        }
                        break;
                    }
                };
                match ours {
                    Err(Unsure) => *unsure += 1,
                    Ok(v) if show(&v) == show(&theirs) => *sure += 1,
                    Ok(v) => problems.push(format!("{sql}\n    for {row:?}\n    SQLite: {theirs:?}, here: {v:?}")),
                }
            }
        }

        fn finish(mut self) {
            let n = self.problems.len();
            self.problems.truncate(12);
            assert!(n == 0, "{n} problems\n{}", self.problems.join("\n"));
        }
    }

    fn own(v: ValueRef, enc: Encoding) -> Val<'static> {
        match v {
            ValueRef::Null => Val::Null,
            ValueRef::Integer(i) => Val::Int(i),
            ValueRef::Real(r) => Val::Real(r),
            ValueRef::Text(t) if enc == Encoding::Utf8 => Val::Text(Cow::Owned(t.to_vec())),
            // SQLite hands out text as UTF-8.
            ValueRef::Text(t) => Val::Text(Cow::Owned(enc.encode(&String::from_utf8_lossy(t)))),
            ValueRef::Blob(t) => Val::Blob(Cow::Owned(t.to_vec())),
        }
    }

    /// Random expressions, many of them slightly broken.
    fn against_sqlite(seed: u64, enc: Encoding) {
        const BIN: [&str; 38] = [
            "+",
            "-",
            "*",
            "/",
            "%",
            "||",
            "&",
            "|",
            "<<",
            ">>",
            "=",
            "==",
            "<>",
            "!=",
            "<",
            "<=",
            ">",
            ">=",
            "AND",
            "OR",
            "IS",
            "IS NOT",
            "IS DISTINCT FROM",
            "IS NOT DISTINCT FROM",
            "=",
            "<",
            "=",
            "AND",
            "OR",
            "||",
            "+",
            "-",
            "<>",
            "LIKE",
            "NOT LIKE",
            "GLOB",
            "->>",
            "IS",
        ];
        fn make(r: &mut dyn FnMut(usize) -> usize, depth: usize, out: &mut Vec<String>) {
            let mut put = |s: &str| out.push(s.to_string());
            if depth == 0 || r(6) == 0 {
                return put(ATOMS[r(ATOMS.len())]);
            }
            let d = depth - 1;
            match r(17) {
                0..=6 => {
                    make(r, d, out);
                    out.push(BIN[r(BIN.len())].into());
                    make(r, d, out);
                }
                7 => {
                    put(["-", "+", "~", "NOT"][r(4)]);
                    make(r, d, out);
                }
                8 | 9 => {
                    put("(");
                    make(r, d, out);
                    out.push(")".into());
                }
                10 => {
                    make(r, d, out);
                    out.push(["ISNULL", "NOTNULL", "NOT NULL", "IS NULL", "IS TRUE", "IS NOT FALSE"][r(6)].into());
                }
                11 => {
                    make(r, d, out);
                    out.push(["BETWEEN", "NOT BETWEEN"][r(2)].into());
                    make(r, d, out);
                    out.push("AND".into());
                    make(r, d, out);
                }
                12 => {
                    make(r, d, out);
                    out.push(["IN (", "NOT IN ("][r(2)].into());
                    for i in 0..r(4) {
                        if i > 0 {
                            out.push(",".into());
                        }
                        make(r, d.min(1), out);
                    }
                    out.push(")".into());
                }
                13 => {
                    put("CASE");
                    if r(2) == 0 {
                        make(r, d, out);
                    }
                    for _ in 0..1 + r(2) {
                        out.push("WHEN".into());
                        make(r, d, out);
                        out.push("THEN".into());
                        make(r, d, out);
                    }
                    if r(2) == 0 {
                        out.push("ELSE".into());
                        make(r, d, out);
                    }
                    out.push("END".into());
                }
                14 => {
                    put("CAST(");
                    make(r, d, out);
                    out.push(
                        ["AS TEXT)", "AS INT)", "AS REAL)", "AS BLOB)", "AS NUMERIC(5, 2))", "AS x y)"][r(6)].into(),
                    );
                }
                15 => {
                    make(r, d, out);
                    out.push(["COLLATE nocase", "COLLATE BINARY", "COLLATE rtrim"][r(3)].into());
                }
                _ => {
                    let f = [
                        "lower",
                        "upper",
                        "length",
                        "abs",
                        "typeof",
                        "ifnull",
                        "coalesce",
                        "nullif",
                        "iif",
                        "hex",
                        "likely",
                        "max",
                        "substr",
                        "substr",
                        "like",
                        "glob",
                        "min",
                        "trim",
                        "ltrim",
                        "rtrim",
                        "replace",
                        "instr",
                        "round",
                        "sign",
                        "json_valid",
                        "json_extract",
                        "json",
                        "json_type",
                        "json_array_length",
                        "date",
                        "datetime",
                        "strftime",
                        "quote",
                        "printf",
                        "concat",
                        "concat_ws",
                        "unicode",
                        "char",
                        "octet_length",
                        "unhex",
                        "zeroblob",
                        "ceil",
                        "trunc",
                        "sqrt",
                        "mod",
                    ];
                    put(f[r(f.len())]);
                    out.push("(".into());
                    for i in 0..1 + r(3) {
                        if i > 0 {
                            out.push(",".into());
                        }
                        make(r, d, out);
                    }
                    out.push(")".into());
                }
            }
        }

        let mut bench = Bench::new(enc);
        let rounds = std::env::var("EXPR_ROUNDS").map_or(20_000, |s| s.parse().unwrap());
        for round in 0..rounds {
            let mut x = (seed << 40 | round as u64).wrapping_add(1).wrapping_mul(0x9e37_79b9_7f4a_7c15);
            let mut r = |n: usize| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                (x >> 20) as usize % n
            };
            let mut words = vec![];
            let depth = 1 + r(4);
            make(&mut r, depth, &mut words);
            if r(3) == 0 {
                let (a, b) = (r(words.len()), r(words.len()));
                match r(4) {
                    0 => drop(words.remove(a)),
                    1 => words.insert(a, words[b].clone()),
                    2 => words.swap(a, b),
                    _ => words[a] = ["(", ")", ",", "nope", "SELECT", ".", "NOT", "=", "[i]", "'"][r(10)].into(),
                }
            }
            let sql = words.join(" ");
            bench.check(&sql);
        }
        let Bench { good, bad, sure, unsure, .. } = bench;
        println!("{seed}: {good} accepted by both, {bad} refused by both; {sure} values equal, {unsure} uncertain");
        bench.finish();
    }

    fn resolve_in(sql: &str, s: &Scope) -> Option<Expr> {
        ast(sql)?.resolve(s)
    }

    fn rare(a: &Ast) -> bool {
        matches!(a, Ast::Rare | Ast::Query) || a.is_vector() || a.children().iter().any(|a| rare(a))
    }

    /// For every operator and function, all values (at @) and pairs of them (@ and #).
    #[test]
    fn as_certain_as_possible() {
        // The last numbers are how many results are uncertain, with UTF-8 and UTF-16.
        let templates = [
            ("- @", 10, 10),
            ("+ @", 5, 5),
            ("~ @", 25, 25),
            ("NOT @", 5, 5),
            ("@ ISNULL", 0, 0),
            ("@ NOTNULL", 0, 0),
            ("@ NOT NULL", 0, 0),
            ("@ IS NULL", 0, 0),
            ("@ IS NOT NULL", 0, 0),
            ("@ IS TRUE", 5, 5),
            ("@ IS NOT FALSE", 5, 5),
            ("@ IS likely(TRUE)", 220, 220),
            ("@ IS unlikely(FALSE)", 220, 220),
            ("@ IS likelihood(TRUE, 0.5)", 220, 220),
            ("@ IS (TRUE COLLATE binary)", 5, 5),
            ("CAST(@ AS TEXT)", 26, 32),
            ("CAST(@ AS INT)", 25, 25),
            ("CAST(@ AS REAL)", 15, 15),
            ("CAST(@ AS BLOB)", 26, 26),
            ("CAST(@ AS NUMERIC)", 25, 25),
            ("lower(@)", 26, 37),
            ("upper(@)", 26, 37),
            ("length(@)", 26, 26),
            ("abs(@)", 97, 97),
            ("typeof(@)", 5, 5),
            ("likely(@)", 5, 5),
            ("unlikely(@)", 5, 5),
            ("likelihood(@, 0.5)", 5, 5),
            ("iif(@, 'y', 'n')", 5, 5),
            ("iif(@, 1)", 5, 5),
            ("if(@, 1, 2)", 5, 5),
            ("iif(NULL, 1, @, 2, 3)", 5, 5),
            ("@ IN ()", 0, 0),
            ("@ NOT IN ()", 0, 0),
            ("@ IN (1, 'abc', NULL)", 5, 5),
            ("@ NOT IN (5, 'abc')", 5, 5),
            ("CASE @ WHEN 5 THEN 'x' WHEN 'abc' THEN 'y' ELSE 'z' END", 5, 5),
            ("CASE WHEN @ THEN 1 END", 5, 5),
            ("@ BETWEEN 0 AND 10", 5, 5),
            ("@ NOT BETWEEN 'a' AND 'b'", 5, 5),
            ("@ COLLATE nocase = 'aBC'", 5, 5),
            ("'aBC' = @ COLLATE nocase", 5, 5),
            ("(@ COLLATE nocase || '') = 'ABC'", 205, 205),
            ("(@ || '') = 'ABC'", 26, 37),
            ("+ @ = 'ABC'", 5, 5),
            ("@ COLLATE rtrim = 'abc    '", 5, 5),
            ("@ LIKE 'A%'", 37, 37),
            ("@ LIKE '1!%' ESCAPE '!'", 51, 51),
            ("@ LIKE '%' ESCAPE '%'", 51, 51),
            ("@ LIKE 'a' ESCAPE 'ab'", 0, 0),
            ("@ LIKE 'a' ESCAPE ''", 0, 0),
            ("@ GLOB '*[a-c]'", 37, 37),
            ("@ GLOB 'a[^x]?'", 37, 37),
            ("typeof(- @)", 10, 10),
            ("typeof(+ @)", 5, 5),
            ("@ = ' 5 '", 5, 5),
            ("@ < '5'", 5, 5),
            ("rowid = @", 5, 5),
            ("@ IS rowid", 5, 5),
            ("typeof(@ + 1)", 15, 15),
            ("typeof(@ * 1.0)", 15, 15),
            ("x'6162' || @", 26, 206),
            ("lower(x'4142') = @", 5, 220),
            ("- - @", 10, 10),
            ("- (@)", 10, 10),
            ("(@) IS TRUE", 5, 5),
            ("NOT NOT @", 5, 5),
            ("NOT @ IS NULL", 0, 0),
            ("current_date = @", 220, 220),
            ("@ + #", 1219, 1219),
            ("@ - #", 1219, 1219),
            ("@ * #", 1219, 1219),
            ("@ / #", 1963, 1963),
            ("@ % #", 1596, 1596),
            ("@ || #", 2052, 2823),
            ("@ & #", 1963, 1963),
            ("@ | #", 1963, 1963),
            ("@ << #", 1963, 1963),
            ("@ >> #", 1963, 1963),
            ("@ = #", 507, 507),
            ("@ <> #", 507, 507),
            ("@ < #", 507, 507),
            ("@ <= #", 507, 507),
            ("@ > #", 507, 507),
            ("@ >= #", 507, 507),
            ("@ IS #", 502, 502),
            ("@ IS NOT #", 502, 502),
            ("@ IS DISTINCT FROM #", 502, 502),
            ("@ AND #", 293, 293),
            ("@ OR #", 175, 175),
            ("nullif(@, #)", 435, 435),
            ("ifnull(@, #)", 234, 234),
            ("coalesce(NULL, @, #)", 234, 234),
            ("@ LIKE #", 2823, 2823),
            ("@ GLOB #", 2823, 2823),
            ("substr(@, #)", 6396, 6396),
            ("substr('abcdef', @, #)", 7628, 7628),
            ("substring(x'616263', @, #)", 7628, 7628),
            ("substr(@, 2, #)", 5902, 5902),
            ("CASE @ WHEN # THEN 1 ELSE 0 END", 507, 507),
            ("@ IN (#, 5)", 489, 489),
            ("@ NOT BETWEEN # AND 7", 507, 507),
            ("@ BETWEEN - 3 AND #", 507, 507),
            ("@ COLLATE nocase = #", 507, 507),
            ("@ < # COLLATE rtrim", 507, 507),
            ("typeof(@ + #)", 1219, 1219),
            ("typeof(@ / #)", 1963, 1963),
            ("CAST(@ AS INT) = #", 1295, 1295),
            ("CAST(@ AS TEXT) = #", 1940, 2180),
            ("nullif(@ COLLATE nocase, #)", 435, 435),
        ];
        let mut atoms: Vec<&str> = ATOMS.iter().copied().filter(|a| !a.contains('(')).collect();
        atoms.sort_unstable();
        atoms.dedup();
        let count = |enc, t: &str| {
            let mut b = Bench::new(enc);
            for x in &atoms {
                let sql = t.replace('@', x);
                if t.contains('#') {
                    atoms.iter().for_each(|y| b.check(&sql.replace('#', y)));
                } else {
                    b.check(&sql);
                }
            }
            let unsure = b.unsure;
            b.finish();
            unsure
        };
        templates.into_par_iter().for_each(|(t, utf8, utf16)| {
            assert_eq!([count(Encoding::Utf8, t), count(Encoding::Utf16le, t)], [utf8, utf16], "{t}");
        });
    }

    #[test]
    fn against_sqlite_a() {
        against_sqlite(1, Encoding::Utf8);
    }

    #[test]
    fn against_sqlite_utf16() {
        against_sqlite(3, Encoding::Utf16le);
        against_sqlite(4, Encoding::Utf16be);
    }

    /// The same with fewer shapes, but with values on which programs like to disagree.
    #[test]
    fn strange_values() {
        use rusqlite::types::Value as V;
        let integers =
            [0, 1, -1, 5, i64::MAX, i64::MIN, i64::MIN + 1, i64::MAX - 1, 1 << 53, (1 << 53) + 1, -(1 << 53) - 1]
                .into_iter()
                .chain([1 << 47, 1 << 51, 1 << 52, 1 << 62, 1_700_000_000_000_000_000, 9_223_372_036_854_774_784]);
        let reals = [0.0, -0.0, 0.5, -0.5, 1.5, 5.0, -1.0, 9_223_372_036_854_774_784.0, 1e15, 1e16, 1e18, 1e19, 1e300]
            .into_iter()
            .chain([1e-300, 5e-324, f64::INFINITY, f64::NEG_INFINITY, 1.7e18, -9_223_372_036_854_775_808.0])
            .chain([47, 51, 52, 53, 63].map(|n| 2f64.powi(n)));
        let texts = "|0|-0|+0|-0.0|0.0|5| 5|5 |5.0|5e0|+5|5x|-5x|0x10|1e1|1e|1e+|.5|5.|.|-|+|e5|inf|Inf|INF|-inf|+inf| inf|inf |infinity|nan|NaN|\
                     info|\t-Inf|- 5|--5|+-5|9223372036854775807|9223372036854775808|-9223372036854775808|-9223372036854775809|\
                     9007199254740993|9007199254740992.0|1e19|2251799813685248|12345678901234567890x|abc|ABC|aBc |abc  |abc\t|\u{e9}|\
                     \u{c9}|\u{df}|\u{130}|\u{212a}|\u{17f}|\u{1f600}|a\u{1f600}b|%|_|a%|[a-c]*|a\0b|a\0B|\x005|5\0|\u{a0}5|\x0b5\x0c|\
                     1_000|\u{ff10}|\u{663}|true|x'41'|\u{feff}5|[]]|^|a-b|inf\u{2014} x|inf\0x|1.5e3|25e-1|10.0";
        let blobs = [
            &b""[..],
            b"5",
            b"abc",
            b"inf",
            b"-0.0",
            b"5\0",
            b"\0",
            b"a\0b",
            b"1.5",
            b"5\x005\0",
            b"0",
            b"\x005",
            b" 5",
        ]
        .into_iter()
        .chain([&b"i\0n\0f\0"[..], b"\0i\0n\0f", b"1e1", b"1\0e\x001\0", b"\0-\x001"]);
        let mut values: Vec<V> = vec![V::Null];
        values.extend(integers.map(V::Integer));
        values.extend(reals.map(V::Real));
        values.extend(texts.split('|').map(|t| V::Text(t.into())));
        values.extend(blobs.map(|b| V::Blob(b.to_vec())));

        const MORE: [&str; 22] = [
            "i",
            "t",
            "b",
            "r",
            "n",
            "u",
            "0",
            "1",
            "-1",
            "2",
            "7",
            "-2.5",
            "62",
            "9223372036854775807",
            "-9223372036854775808",
            "'5'",
            "'inf'",
            "x'35'",
            "''",
            "NULL",
            "TRUE",
            "'abc'",
        ];
        const BIN: [&str; 24] = [
            "+", "-", "*", "/", "%", "||", "&", "|", "<<", ">>", "=", "<>", "<", "<=", ">", "AND", "OR", "AND", "OR",
            "IS", "IS NOT", "LIKE", "GLOB", "%",
        ];
        fn make(r: &mut dyn FnMut(usize) -> usize, depth: usize) -> String {
            if depth == 0 || r(8) == 0 {
                return MORE[r(MORE.len())].into();
            }
            let d = depth - 1;
            let a = make(r, d);
            match r(22) {
                0..=6 => format!("({a}) {} ({})", BIN[r(BIN.len())], make(r, d)),
                7 => format!("{} {} {}", MORE[r(MORE.len())], BIN[r(BIN.len())], MORE[r(MORE.len())]),
                8 => format!("{}({a})", ["-", "+", "~", "NOT "][r(4)]),
                9 => format!(
                    "({a}) {}",
                    ["ISNULL", "NOTNULL", "IS TRUE", "IS NOT FALSE", "IS NOT TRUE", "IS FALSE"][r(6)]
                ),
                10 => format!("({a}) {} ({}) AND ({})", ["BETWEEN", "NOT BETWEEN"][r(2)], make(r, d), make(r, d)),
                11 => format!("({a}) {} ({}, {})", ["IN", "NOT IN"][r(2)], make(r, d), make(r, d)),
                12 => format!("CAST({a} AS {})", ["TEXT", "INT", "REAL", "BLOB", "NUMERIC"][r(5)]),
                13 => format!("({a}) COLLATE {}", ["nocase", "rtrim", "binary"][r(3)]),
                14 => format!("CASE {a} WHEN {} THEN {} ELSE {} END", make(r, d), make(r, d), make(r, d)),
                15 => format!(
                    "substr({a}, {})",
                    ["1", "2", "-2", "1, 2", "-2, 1", "3, -2", "2, 100", "-9, 8", "-1, -1"][r(9)]
                ),
                16 => format!("({a}) IS likely(TRUE) COLLATE nocase"),
                17 => format!(
                    "{}({a})",
                    ["trim", "ltrim", "rtrim", "hex", "round", "sign", "json_valid", "abs", "length", "typeof"][r(10)]
                ),
                18 => format!(
                    "{}({a}, {})",
                    ["trim", "ltrim", "rtrim", "instr", "round", "min", "max", "min", "max", "nullif"][r(10)],
                    make(r, d)
                ),
                19 => format!("replace({a}, {}, {})", make(r, d), make(r, d)),
                _ => format!("{}({a})", ["lower", "upper", "length", "abs", "abs", "typeof", "likely"][r(7)]),
            }
        }
        let rounds = std::env::var("EXPR_ROUNDS").map_or(20_000, |s| s.parse().unwrap()) / 10;
        let all = [Encoding::Utf8, Encoding::Utf16le, Encoding::Utf16be, Encoding::Utf8];
        let counts: Vec<_> = all
            .into_par_iter()
            .enumerate()
            .map(|(k, enc)| {
                let mut x = (k as u64 + 77).wrapping_mul(0x9e37_79b9_7f4a_7c15);
                let mut r = move |n: usize| {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    (x >> 20) as usize % n
                };
                let mut bench = Bench::new(enc);
                bench.c.execute_batch("DELETE FROM tab").unwrap();
                for n in 0..values.len() * 2 {
                    // At first the same value everywhere, and then a mixture.
                    let row: Vec<&V> =
                        (0..COLS.len()).map(|_| values.get(n).unwrap_or(&values[r(values.len())])).collect();
                    let _ =
                        bench.c.execute("INSERT INTO tab VALUES (?, ?, ?, ?, ?, ?)", rusqlite::params_from_iter(row));
                }
                bench.read_rows();
                for (n, _) in COLS {
                    for f in [
                        "CAST(@ AS INT)",
                        "CAST(@ AS REAL)",
                        "CAST(@ AS NUMERIC)",
                        "CAST(@ AS TEXT)",
                        "CAST(@ AS BLOB)",
                        "@ + 0",
                        "@ * 1",
                        "-@",
                        "abs(@)",
                        "NOT @",
                        "@ IS TRUE",
                        "@ % 7",
                        "7 % @",
                        "@ & -1",
                        "typeof(@)",
                        "@ / 2",
                        "length(@)",
                        "lower(@)",
                        "upper(@)",
                        "@ || ''",
                        "@ > 5",
                        "@ + 0 < 1000",
                        "abs(@) > 0 OR 1 = 1",
                        "abs(@) > 0 AND 0 = 1",
                        "1 = 1 OR abs(@)",
                        "@ IN (1, abs(@))",
                        "@ IS likelihood(TRUE, 0.5) COLLATE nocase",
                    ] {
                        bench.check(&f.replace('@', n));
                    }
                }
                for _ in 0..rounds {
                    let depth = 1 + r(3);
                    let sql = make(&mut r, depth);
                    bench.check(&sql);
                }
                let counts = (bench.sure, bench.unsure);
                bench.finish();
                counts
            })
            .collect();
        println!("equal and uncertain values: {counts:?}");
        assert!(counts.iter().all(|(sure, unsure)| sure > unsure));
    }

    #[test]
    fn against_sqlite_b() {
        against_sqlite(2, Encoding::Utf8);
    }
}
