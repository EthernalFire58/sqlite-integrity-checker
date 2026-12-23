//! Turns the SQL text stored in `sqlite_schema` into the layout of tables and indexes.

use crate::sql::*;
use crate::value::{Coll, Encoding, Val, portable_decimal, real_as_int, text_to_number};
use std::borrow::Cow;

#[derive(Clone, Debug)]
pub enum Default {
    Value(Val<'static>),
    /// The default could not be evaluated.
    Unknown,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Generated {
    No,
    Virtual,
    Stored,
}

#[derive(Debug)]
pub struct Column {
    pub name: String,
    pub affinity: Affinity,
    pub coll: Coll,
    pub not_null: bool,
    pub default: Default,
    pub generated: Generated,
    /// Upper-case declared type, for STRICT tables.
    pub strict_type: String,
    /// Position in the stored record; `None` for virtual columns.
    pub stored: Option<usize>,
}

#[derive(Clone, PartialEq, Debug)]
pub struct KeyPart {
    /// `None` for an expression.
    pub col: Option<usize>,
    pub coll: Coll,
    pub desc: bool,
}

#[derive(Debug)]
pub struct Constraint {
    pub key: Vec<KeyPart>,
    pub primary: bool,
}

#[derive(Debug)]
pub struct Table {
    pub name: String,
    pub cols: Vec<Column>,
    /// The INTEGER PRIMARY KEY column, stored as the rowid.
    pub rowid_alias: Option<usize>,
    pub without_rowid: bool,
    pub strict: bool,
    /// UNIQUE and PRIMARY KEY constraints, in the order that numbers the automatic indexes.
    pub constraints: Vec<Constraint>,
    pub checks: Vec<Option<Pred>>,
}

#[derive(Debug)]
pub enum Filter {
    All,
    Where(Pred),
    Unsupported,
}

#[derive(Debug)]
pub struct Index {
    pub name: String,
    pub table: String,
    pub key: Vec<KeyPart>,
    pub unique: bool,
    pub filter: Filter,
}

fn affinity(ty: &str) -> Affinity {
    let t = ty.to_ascii_lowercase();
    let first = |ws: &[&str]| ws.iter().any(|w| t.contains(w));
    if first(&["int"]) {
        Affinity::Integer
    } else if first(&["char", "clob", "text"]) {
        Affinity::Text
    } else if t.is_empty() || first(&["blob"]) {
        Affinity::Blob
    } else if first(&["real", "floa", "doub"]) {
        Affinity::Real
    } else {
        Affinity::Numeric
    }
}

/// The name of the virtual table that `sql` creates.
pub fn virtual_table(sql: &str) -> Option<String> {
    let t = tokenize(sql)?;
    let mut c = Cur { t: &t, i: 0 };
    let name = (c.kw("create") && c.kw("virtual") && c.kw("table")).then(|| c.next()?.name())??;
    (c.kw("using") && c.next()?.name().is_some()).then(|| name.to_string())
}

fn is_rowid(name: &str) -> bool {
    ["rowid", "oid", "_rowid_"].iter().any(|r| name.eq_ignore_ascii_case(r))
}

/// Converts a DEFAULT literal the way storing it in the column would.
fn apply_affinity(v: Val<'static>, a: Affinity, enc: Encoding) -> Default {
    Default::Value(match v {
        Val::Text(t) if a.is_numeric() => match text_to_number(&enc.decode(&t)) {
            Some(Val::Real(_)) if !portable_decimal(&String::from_utf8_lossy(&enc.decode(&t))) => return Default::Unknown,
            Some(n) => n,
            None if t.contains(&0) && enc == Encoding::Utf8 => return Default::Unknown,
            None => Val::Text(t),
        },
        Val::Int(i) if a == Affinity::Text => Val::Text(Cow::Owned(enc.encode(&i.to_string()))),
        // SQLite's float formatting is not reproduced here.
        Val::Real(_) if a == Affinity::Text => return Default::Unknown,
        Val::Real(r) if a.is_numeric() => real_as_int(r).map_or(Val::Real(r), Val::Int),
        v => v,
    })
}

/// Cursor over a token slice.
struct Cur<'t> {
    t: &'t [Tok],
    i: usize,
}

impl<'t> Cur<'t> {
    fn peek(&self) -> Option<&'t Tok> {
        self.t.get(self.i)
    }
    fn next(&mut self) -> Option<&'t Tok> {
        self.i += 1;
        self.t.get(self.i - 1)
    }
    fn at(&self, kw: &str) -> bool {
        self.peek().is_some_and(|t| t.is_kw(kw))
    }
    fn kw(&mut self, kw: &str) -> bool {
        let hit = self.at(kw);
        self.i += usize::from(hit);
        hit
    }
    fn parens(&mut self) -> Option<&'t [Tok]> {
        self.peek().filter(|t| t.is_sym("("))?;
        let end = close_paren(self.t, self.i)?;
        let inner = &self.t[self.i + 1..end - 1];
        self.i = end;
        Some(inner)
    }
    fn one_of(&mut self, words: &[&str]) -> Option<()> {
        words.iter().any(|w| self.kw(w)).then_some(())
    }
    fn conflict(&mut self) -> Option<()> {
        if self.at("on") && self.t.get(self.i + 1).is_some_and(|t| t.is_kw("conflict")) {
            self.i += 2;
            self.one_of(&["rollback", "abort", "fail", "ignore", "replace"])?;
        }
        Some(())
    }
    fn references(&mut self) -> Option<()> {
        self.next()?.name()?;
        if self.peek().is_some_and(|t| t.is_sym("(")) {
            self.parens()?;
        }
        loop {
            if self.kw("on") {
                self.one_of(&["delete", "update", "insert"])?;
                if self.kw("set") {
                    self.one_of(&["null", "default"])?;
                } else if self.kw("no") {
                    self.one_of(&["action"])?;
                } else {
                    self.one_of(&["cascade", "restrict"])?;
                }
            } else if self.kw("match") {
                self.next()?;
            } else if self.at("not") && self.t.get(self.i + 1).is_some_and(|t| t.is_kw("deferrable")) {
                self.i += 1;
            } else if self.kw("deferrable") {
                if self.kw("initially") {
                    self.one_of(&["deferred", "immediate"])?;
                }
            } else {
                return Some(());
            }
        }
    }
}

const CONSTRAINT_KW: [&str; 11] = [
    "constraint", "primary", "not", "null", "unique", "check", "default", "collate", "references", "generated", "as",
];

/// Before all columns are known, a missing collation means "that of the column".
struct RawPart {
    col: Option<usize>,
    coll: Option<Coll>,
    desc: bool,
}

struct RawConstraint {
    key: Vec<RawPart>,
    primary: bool,
}

fn key_parts(t: &[Tok], names: &[String]) -> Option<Vec<RawPart>> {
    split_commas(t)
        .into_iter()
        .map(|mut t| {
            let mut desc = false;
            if let [head @ .., last] = t
                && (last.is_kw("asc") || last.is_kw("desc"))
            {
                desc = last.is_kw("desc");
                t = head;
            }
            let mut coll = None;
            loop {
                t = strip_parens(t);
                match t {
                    [head @ .., c, name] if c.is_kw("collate") && !head.is_empty() => {
                        // The outermost COLLATE wins.
                        coll.get_or_insert(Coll::from_name(name.name()?));
                        t = head;
                    }
                    _ => break,
                }
            }
            let col = match t {
                [] => return None,
                [k] => k.name().and_then(|n| names.iter().position(|c| c.eq_ignore_ascii_case(n))),
                _ => None,
            };
            if col.is_none() && !plausible(t, &|n| names.iter().any(|c| c.eq_ignore_ascii_case(n))) {
                return None;
            }
            if col.is_none() && coll.is_none() {
                // Order of an expression: depends on the columns inside, so do not guess.
                coll = Some(Coll::Unknown("expression".into()));
            }
            Some(RawPart { col, coll, desc })
        })
        .collect()
}

impl Table {
    pub fn col(&self, name: &str) -> Option<usize> {
        self.cols.iter().position(|c| c.name.eq_ignore_ascii_case(name))
    }

    pub fn primary(&self) -> Option<&Constraint> {
        self.constraints.iter().find(|c| c.primary)
    }

    fn info(&self, name: &str) -> Option<ColInfo> {
        let index = self.col(name)?;
        let c = &self.cols[index];
        // Virtual columns are not stored, so their value is unknown here.
        c.stored.or(self.rowid_alias.filter(|&a| a == index))?;
        Some(ColInfo { index, affinity: c.affinity, coll: c.coll.clone() })
    }

    /// `desc_ok` is false for the legacy file format, which ignores DESC in indexes.
    pub fn parse(sql: &str, enc: Encoding, desc_ok: bool) -> Option<Table> {
        let t = tokenize(sql)?;
        let mut c = Cur { t: &t, i: 0 };
        if !c.kw("create") {
            return None;
        }
        let _ = c.kw("temp") || c.kw("temporary");
        if !c.kw("table") {
            return None;
        }
        if c.kw("if") {
            c.i += 2;
        }
        let mut name = c.next()?.name()?.to_string();
        if c.peek()?.is_sym(".") {
            c.i += 1;
            name = c.next()?.name()?.to_string();
        }
        let body = c.parens()?;
        let (mut without_rowid, mut strict) = (false, false);
        for opt in split_commas(&t[c.i..]) {
            match opt {
                [] => {}
                [a, b] if a.is_kw("without") && b.is_kw("rowid") => without_rowid = true,
                [a] if a.is_kw("strict") => strict = true,
                [a] if a.is_sym(";") => {}
                _ => return None,
            }
        }

        let mut table = Table {
            name,
            cols: vec![],
            rowid_alias: None,
            without_rowid,
            strict,
            constraints: vec![],
            checks: vec![],
        };
        let mut raw = vec![];
        let mut checks = vec![];
        let mut generated: Vec<&[Tok]> = vec![];
        let mut names = vec![];
        let mut pk_cols = vec![];
        let mut alias_desc = false;
        let mut in_constraints = false;
        for item in split_commas(body) {
            let is_table_constraint = !names.is_empty()
                && item.first().is_some_and(|k| {
                    ["constraint", "primary", "unique", "check", "foreign"].iter().any(|w| k.is_kw(w))
                });
            let mut c = Cur { t: item, i: 0 };
            if in_constraints && !is_table_constraint {
                return None;
            }
            in_constraints = is_table_constraint;
            if is_table_constraint {
                while c.peek().is_some() {
                    if c.kw("constraint") {
                        c.next()?;
                    } else if c.kw("primary") {
                        c.kw("key").then_some(())?;
                        let mut inner = c.parens()?;
                        if let [head @ .., a] = inner
                            && a.is_kw("autoincrement")
                        {
                            inner = head;
                        }
                        let key = key_parts(inner, &names)?;
                        c.conflict()?;
                        if let [RawPart { col: Some(col), desc, .. }] = key[..]
                            && table.cols[col].strict_type == "INTEGER"
                        {
                            table.rowid_alias = Some(col);
                            alias_desc = desc;
                            pk_cols.push(col);
                            continue;
                        }
                        pk_cols.extend(key.iter().filter_map(|k| k.col));
                        raw.push(RawConstraint { key, primary: true });
                    } else if c.kw("unique") {
                        let key = key_parts(c.parens()?, &names)?;
                        c.conflict()?;
                        raw.push(RawConstraint { key, primary: false });
                    } else if c.kw("check") {
                        checks.push(c.parens()?);
                        c.conflict()?;
                    } else if c.kw("foreign") {
                        c.kw("key").then_some(())?;
                        c.parens()?;
                        c.kw("references").then_some(())?;
                        c.references()?;
                    } else {
                        return None;
                    }
                }
                continue;
            }

            let index = names.len();
            let cname = c.next()?.name()?.to_string();
            names.push(cname.clone());
            let mut ty = String::new();
            while let Some(k) = c.peek() {
                if CONSTRAINT_KW.iter().any(|w| k.is_kw(w)) {
                    break;
                }
                if k.is_sym("(") {
                    let inner = c.parens()?;
                    // Only one or two signed numbers may appear here; they mean nothing.
                    let number = |t: &[Tok]| match t {
                        [Tok::Num(_)] => true,
                        [sign, Tok::Num(_)] => sign.is_sym("-") || sign.is_sym("+"),
                        _ => false,
                    };
                    let args = split_commas(inner);
                    if ty.is_empty() || args.len() > 2 || !args.iter().all(|t| number(t)) {
                        return None;
                    }
                    break;
                } else {
                    if !ty.is_empty() {
                        ty.push(' ');
                    }
                    ty.push_str(k.name()?);
                    c.i += 1;
                }
            }
            let mut aff = affinity(&ty);
            let ty = ty.to_ascii_uppercase();
            if strict && ty == "ANY" {
                aff = Affinity::Blob;
            }
            let mut col = Column {
                name: cname,
                affinity: aff,
                coll: Coll::Binary,
                not_null: false,
                default: Default::Value(Val::Null),
                generated: Generated::No,
                strict_type: ty,
                stored: None,
            };
            while c.peek().is_some() {
                if c.kw("constraint") {
                    c.next()?;
                } else if c.kw("primary") {
                    c.kw("key").then_some(())?;
                    let desc = c.kw("desc");
                    c.kw("asc");
                    c.conflict()?;
                    c.kw("autoincrement");
                    pk_cols.push(index);
                    if col.strict_type == "INTEGER" && !desc {
                        table.rowid_alias = Some(index);
                    } else {
                        raw.push(RawConstraint { key: vec![RawPart { col: Some(index), coll: None, desc }], primary: true });
                    }
                } else if c.kw("not") {
                    c.kw("null").then_some(())?;
                    c.conflict()?;
                    col.not_null = true;
                } else if c.kw("null") {
                    c.conflict()?;
                } else if c.kw("unique") {
                    c.conflict()?;
                    raw.push(RawConstraint { key: vec![RawPart { col: Some(index), coll: None, desc: false }], primary: false });
                } else if c.kw("check") {
                    checks.push(c.parens()?);
                    c.conflict()?;
                } else if c.kw("default") {
                    let st = c.i;
                    if c.peek()?.is_sym("(") {
                        c.parens()?;
                    } else {
                        if c.peek()?.is_sym("-") || c.peek()?.is_sym("+") {
                            c.i += 1;
                            matches!(c.peek()?, Tok::Num(_)).then_some(())?;
                        }
                        c.next()?;
                    }
                    let t = &item[st..c.i];
                    col.default = match (literal(t, enc), t) {
                        (Some(v), _) => apply_affinity(v, aff, enc),
                        // DEFAULT name means the string 'name', except for CURRENT_TIME and friends.
                        (None, [Tok::Id(s, _)]) if !s.to_ascii_lowercase().starts_with("current_") => {
                            apply_affinity(Val::Text(Cow::Owned(enc.encode(s))), aff, enc)
                        }
                        _ => Default::Unknown,
                    };
                } else if c.kw("collate") {
                    col.coll = Coll::from_name(c.next()?.name()?);
                } else if c.kw("references") {
                    c.references()?;
                } else if c.at("generated") || c.at("as") {
                    if c.kw("generated") {
                        c.kw("always").then_some(())?;
                    }
                    c.kw("as").then_some(())?;
                    generated.push(c.parens()?);
                    col.generated = if c.kw("stored") { Generated::Stored } else { Generated::Virtual };
                    c.kw("virtual");
                } else {
                    return None;
                }
            }
            table.cols.push(col);
        }
        if names.is_empty() {
            return None;
        }

        if without_rowid && let Some(a) = table.rowid_alias.take() {
            raw.push(RawConstraint { key: vec![RawPart { col: Some(a), coll: None, desc: alias_desc }], primary: true });
        }
        for r in raw {
            let key = table.resolve(r.key, desc_ok);
            let same = |c: &&mut Constraint| {
                c.key.len() == key.len()
                    && c.key.iter().zip(&key).all(|(a, b)| a.col == b.col && a.coll == b.coll)
            };
            // An identical constraint reuses the existing index.
            match table.constraints.iter_mut().find(same) {
                Some(c) => c.primary |= r.primary,
                None => table.constraints.push(Constraint { key, primary: r.primary }),
            }
        }
        if without_rowid {
            let pk = table.constraints.iter_mut().find(|c| c.primary)?;
            let mut out: Vec<KeyPart> = vec![];
            for k in pk.key.drain(..) {
                if !out.iter().any(|o| o.col == k.col && o.coll == k.coll) {
                    out.push(k);
                }
            }
            pk.key = out;
        }
        if without_rowid || strict {
            for c in pk_cols {
                if Some(c) != table.rowid_alias {
                    table.cols[c].not_null = true;
                }
            }
        }
        table.place_columns();
        if !checks.iter().chain(&generated).all(|t| plausible(t, &|n| table.col(n).is_some() || is_rowid(n))) {
            return None;
        }
        const STRICT_TYPES: [&str; 6] = ["INT", "INTEGER", "REAL", "TEXT", "BLOB", "ANY"];
        if strict && !table.cols.iter().all(|c| STRICT_TYPES.contains(&c.strict_type.as_str())) {
            return None;
        }
        table.checks = checks.iter().map(|t| Pred::parse(t, &|n| table.info(n), enc)).collect();
        Some(table)
    }

    fn resolve(&self, raw: Vec<RawPart>, desc_ok: bool) -> Vec<KeyPart> {
        raw.into_iter()
            .map(|r| KeyPart {
                coll: r.coll.unwrap_or_else(|| r.col.map_or(Coll::Binary, |c| self.cols[c].coll.clone())),
                col: r.col,
                desc: r.desc && desc_ok,
            })
            .collect()
    }

    /// WITHOUT ROWID records start with the primary key; others are in declaration order.
    fn place_columns(&mut self) {
        let mut next = 0;
        if self.without_rowid
            && let Some(pk) = self.constraints.iter().find(|c| c.primary)
        {
            // A column listed twice, with different collations, is also stored twice.
            for (i, k) in pk.key.iter().enumerate() {
                if let Some(c) = k.col {
                    self.cols[c].stored.get_or_insert(i);
                }
            }
            next = pk.key.len();
        }
        for c in &mut self.cols {
            if c.stored.is_none() && c.generated != Generated::Virtual {
                c.stored = Some(next);
                next += 1;
            }
        }
    }

    /// Parses CREATE INDEX for an index on this table.
    pub fn index(&self, sql: &str, enc: Encoding, desc_ok: bool) -> Option<Index> {
        let t = tokenize(sql)?;
        let mut c = Cur { t: &t, i: 0 };
        if !c.kw("create") {
            return None;
        }
        let unique = c.kw("unique");
        c.kw("index").then_some(())?;
        let mut name = c.next()?.name()?;
        while !c.kw("on") {
            // IF NOT EXISTS, or a schema prefix.
            name = c.next()?.name().unwrap_or(name);
        }
        let on = c.next()?.name()?;
        let names: Vec<String> = self.cols.iter().map(|c| c.name.clone()).collect();
        let key = self.resolve(key_parts(c.parens()?, &names)?, desc_ok);
        let filter = if c.kw("where") {
            match Pred::parse(&t[c.i..], &|n| self.info(n), enc) {
                Some(p) => Filter::Where(p),
                None => {
                    plausible(&t[c.i..], &|n| self.col(n).is_some()).then_some(())?;
                    Filter::Unsupported
                }
            }
        } else if c.peek().is_none() {
            Filter::All
        } else {
            return None;
        };
        Some(Index { name: name.to_string(), table: on.to_string(), key, unique, filter })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(sql: &str) -> Table {
        Table::parse(sql, Encoding::Utf8, true).unwrap_or_else(|| panic!("did not parse: {sql}"))
    }

    #[test]
    fn columns_and_constraints() {
        let t = table(
            "CREATE TABLE \"my t\"(id INTEGER PRIMARY KEY AUTOINCREMENT, [a b] VARCHAR(10,2) NOT NULL DEFAULT 'x,y' \
             COLLATE nocase, c DOUBLE PRECISION DEFAULT -1.5 CHECK (c < 5) REFERENCES o(x) ON DELETE SET NULL, \
             d AS (c*2), e INT GENERATED ALWAYS AS (c+1) STORED, UNIQUE(c, \"a b\" COLLATE rtrim) \
             CONSTRAINT z FOREIGN KEY(c) REFERENCES o)",
        );
        assert_eq!(t.name, "my t");
        assert_eq!(t.rowid_alias, Some(0));
        assert_eq!(t.cols.iter().map(|c| c.stored).collect::<Vec<_>>(), [Some(0), Some(1), Some(2), None, Some(3)]);
        assert_eq!(t.cols[1].coll, Coll::NoCase);
        assert_eq!(t.cols[2].affinity, Affinity::Real);
        assert!(t.cols[1].not_null && !t.cols[2].not_null);
        assert_eq!(t.constraints.len(), 1);
        assert_eq!(t.constraints[0].key[1].coll, Coll::Rtrim);
        assert!(t.checks[0].is_some());
    }

    #[test]
    fn rowid_alias_quirks() {
        assert_eq!(table("CREATE TABLE t(a INTEGER PRIMARY KEY DESC)").rowid_alias, None);
        assert_eq!(table("CREATE TABLE t(a INTEGER, PRIMARY KEY(a DESC))").rowid_alias, Some(0));
        assert_eq!(table("CREATE TABLE t(a INT PRIMARY KEY)").rowid_alias, None);
        let t = table("CREATE TABLE t(a INTEGER PRIMARY KEY, b UNIQUE) WITHOUT ROWID");
        assert_eq!(t.rowid_alias, None);
        assert!(!t.constraints[0].primary && t.constraints[1].primary);
    }

    #[test]
    fn without_rowid_layout() {
        let t = table("CREATE TABLE t(a ANY, b INT, c TEXT, PRIMARY KEY(c, a, c)) WITHOUT ROWID, STRICT");
        assert_eq!(t.cols.iter().map(|c| c.stored).collect::<Vec<_>>(), [Some(1), Some(2), Some(0)]);
        let t2 = table("CREATE TABLE t(x, a, b, PRIMARY KEY(a, a COLLATE nocase)) WITHOUT ROWID");
        assert_eq!(t2.cols.iter().map(|c| c.stored).collect::<Vec<_>>(), [Some(2), Some(0), Some(3)]);
        assert!(t.cols[0].not_null && !t.cols[1].not_null);
    }

    #[test]
    fn duplicate_constraints_share_an_index() {
        let t = table("CREATE TABLE t(a UNIQUE, b, UNIQUE(a), UNIQUE(a COLLATE nocase), PRIMARY KEY(a))");
        assert_eq!(t.constraints.len(), 2);
        assert!(t.constraints[0].primary);
    }

    #[test]
    fn indexes() {
        let t = table("CREATE TABLE t(a, b TEXT, v AS (a+1))");
        let ix = |s| t.index(s, Encoding::Utf8, true).unwrap();
        let i = ix("CREATE UNIQUE INDEX i ON t(b COLLATE NOCASE DESC, (a), lower(b), v) WHERE a IS NOT NULL");
        assert!(i.unique && matches!(i.filter, Filter::Where(_)));
        assert_eq!(i.key.iter().map(|k| k.col).collect::<Vec<_>>(), [Some(1), Some(0), None, Some(2)]);
        assert!(i.key[0].desc && i.key[0].coll == Coll::NoCase);
        assert!(matches!(ix("CREATE INDEX i ON t(a) WHERE a % 2").filter, Filter::Unsupported));
        assert!(matches!(ix("CREATE INDEX i ON t(a) WHERE v > 1").filter, Filter::Unsupported));
    }
}
