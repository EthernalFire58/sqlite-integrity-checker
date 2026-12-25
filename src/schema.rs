//! Turns the SQL text stored in `sqlite_schema` into the layout of tables and indexes.
//!
//! `None` means that SQLite would refuse the definition, or, rarely, that it uses something
//! which is not supported here.

use crate::expr::{Affinity, Ast, ColInfo, ColumnType, Expr, MAX_COLUMNS, Place, Scope, column_type};
use crate::sql::{Cur, Quote, Tok, is_join_word, tokenize};
use crate::value::{Coll, Encoding, Val};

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
    /// Computes a virtual column.
    pub expr: Option<Expr>,
    /// False if some value of this column cannot be known here.
    pub certain: bool,
    /// Upper-case declared type, for STRICT tables.
    pub strict_type: String,
    /// Position in the stored record; `None` for virtual columns.
    pub stored: Option<usize>,
}

#[derive(Clone, Debug)]
pub enum Key {
    Col(usize),
    Expr(Expr),
}

#[derive(Clone, Debug)]
pub struct KeyPart {
    pub key: Key,
    pub coll: Coll,
    pub desc: bool,
}

impl KeyPart {
    pub fn col(&self) -> Option<usize> {
        match self.key {
            Key::Col(c) => Some(c),
            Key::Expr(_) => None,
        }
    }
    /// The same column with the same collation.
    pub fn same(&self, o: &KeyPart) -> bool {
        self.col().is_some() && self.col() == o.col() && self.coll == o.coll
    }
}

#[derive(Debug)]
pub struct Constraint {
    pub key: Vec<KeyPart>,
    pub primary: bool,
    conflict: Option<usize>,
}

/// `from` refers to `to` in `table`, or to its primary key.
#[derive(Debug)]
pub struct Foreign {
    pub from: Vec<usize>,
    pub table: String,
    pub to: Option<Vec<String>>,
}

#[derive(Debug)]
pub struct Table {
    pub name: String,
    pub cols: Vec<Column>,
    /// The INTEGER PRIMARY KEY column, stored as the rowid.
    pub rowid_alias: Option<usize>,
    pub without_rowid: bool,
    pub autoincrement: bool,
    pub strict: bool,
    /// UNIQUE and PRIMARY KEY constraints, in the order that numbers the automatic indexes.
    pub constraints: Vec<Constraint>,
    pub checks: Vec<Expr>,
    pub foreign: Vec<Foreign>,
    /// Every function used in the definition that SQLite does not have.
    pub unknown_functions: Vec<String>,
}

#[derive(Debug)]
pub struct Index {
    pub name: String,
    pub table: String,
    pub key: Vec<KeyPart>,
    pub unique: bool,
    pub filter: Option<Expr>,
}

pub struct Virtual {
    pub name: String,
    /// What implements it, in lower case.
    pub module: String,
    /// The parameters, except for empty ones, which SQLite ignores.
    pub args: Vec<String>,
}

/// The virtual table that `sql` creates.
pub fn virtual_table(sql: &str) -> Option<Virtual> {
    let t = tokenize(sql);
    let mut c = Cur::new(&t);
    c.need(&["create", "virtual", "table"])?;
    if_not_exists(&mut c)?;
    let name = c.name()?.to_string();
    c.need(&["using"])?;
    let module = c.name()?.to_ascii_lowercase();
    let mut args = vec![];
    if c.sym("(") {
        let (mut depth, mut from) = (1, c.i);
        while depth > 0 {
            if depth == 1 && (c.at_sym(",") || c.at_sym(")")) {
                args.extend(Some(c.text(from)).filter(|a| c.i > from && !a.is_empty()).map(str::to_string));
                from = c.i + 1;
            }
            match c.next()? {
                Tok::Sym("(") => depth += 1,
                Tok::Sym(")") => depth -= 1,
                Tok::Illegal => return None,
                _ => {}
            }
        }
    }
    c.end()?;
    Some(Virtual { name, module, args })
}

pub fn if_not_exists(c: &mut Cur) -> Option<()> {
    if c.kw("if") { c.need(&["not", "exists"]) } else { Some(()) }
}

/// `ON CONFLICT action`, if present.
fn conflict(c: &mut Cur) -> Option<Option<usize>> {
    if !(c.at("on") && c.peek2().is_some_and(|t| t.is_kw("conflict"))) {
        return Some(None);
    }
    c.i += 2;
    conflict_action(c).map(Some)
}

pub fn conflict_action(c: &mut Cur) -> Option<usize> {
    c.one_of(&["rollback", "abort", "fail", "ignore", "replace"])
}

/// `( name [COLLATE name] [ASC | DESC], ... )`
pub fn names(c: &mut Cur) -> Option<Vec<String>> {
    c.need_sym("(")?;
    let mut out = vec![];
    loop {
        out.push(c.name()?.to_string());
        if c.kw("collate") {
            c.next()?.plain_name()?;
        }
        let _ = c.kw("asc") || c.kw("desc");
        if c.sym(")") {
            return Some(out);
        }
        c.need_sym(",")?;
    }
}

/// What follows REFERENCES, for as many columns as there are in `from`.
fn references(c: &mut Cur, from: Vec<usize>) -> Option<Foreign> {
    let table = c.name()?.to_string();
    let to = if c.at_sym("(") { Some(names(c)?) } else { None };
    loop {
        if c.kw("on") {
            c.one_of(&["delete", "update", "insert"])?;
            if c.kw("set") {
                c.one_of(&["null", "default"])?;
            } else if c.kw("no") {
                c.need(&["action"])?;
            } else {
                c.one_of(&["cascade", "restrict"])?;
            }
        } else if c.kw("match") {
            c.name()?;
        } else {
            return to.as_ref().is_none_or(|t| t.len() == from.len()).then_some(Foreign { from, table, to });
        }
    }
}

/// `[NOT] DEFERRABLE ...`, if present.
fn deferrable(c: &mut Cur) -> Option<bool> {
    if c.at("not") && c.peek2().is_some_and(|t| t.is_kw("deferrable")) {
        c.i += 1;
    }
    if !c.kw("deferrable") {
        return Some(false);
    }
    if c.kw("initially") {
        c.one_of(&["deferred", "immediate"])?;
    }
    Some(true)
}

/// `expr [ASC | DESC], ...`, up to but excluding what ends the list.
fn sort_list(c: &mut Cur) -> Option<Vec<(Ast, bool)>> {
    let mut out = vec![];
    loop {
        let e = Ast::parse(c)?;
        let desc = c.kw("desc");
        if !desc {
            c.kw("asc");
        }
        out.push((e, desc));
        if !c.sym(",") {
            return (out.len() <= MAX_COLUMNS).then_some(out);
        }
    }
}

/// The name that a key part consists of, if it does. A string counts as well.
fn key_name(a: &Ast) -> Option<&str> {
    match a {
        Ast::Name(n, _) | Ast::Str(n) => Some(n),
        _ => None,
    }
}

/// Before all columns are known, a missing collation means "that of the column".
struct RawPart {
    col: usize,
    coll: Option<Coll>,
    desc: bool,
}

struct RawConstraint {
    key: Vec<RawPart>,
    primary: bool,
    conflict: Option<usize>,
}

/// What is collected while reading the columns and constraints of a table.
struct Builder {
    cols: Vec<Column>,
    raw: Vec<RawConstraint>,
    checks: Vec<Ast>,
    foreign: Vec<Foreign>,
    generated: Vec<(usize, Ast)>,
    rowid_alias: Option<usize>,
    alias_desc: bool,
    alias_conflict: Option<usize>,
    pk_cols: Option<Vec<usize>>,
    autoincrement: bool,
}

impl Builder {
    fn new() -> Builder {
        Builder {
            cols: vec![],
            raw: vec![],
            checks: vec![],
            foreign: vec![],
            generated: vec![],
            rowid_alias: None,
            alias_desc: false,
            alias_conflict: None,
            pk_cols: None,
            autoincrement: false,
        }
    }

    fn col(&self, name: &str) -> Option<usize> {
        self.cols.iter().position(|c| c.name.eq_ignore_ascii_case(name))
    }

    fn primary_key(&mut self, key: Vec<RawPart>, inline: bool, conflict: Option<usize>, auto: bool) -> Option<()> {
        if self.pk_cols.is_some() {
            return None;
        }
        self.pk_cols = Some(key.iter().map(|k| k.col).collect());
        if let [RawPart { col, desc, .. }] = key[..]
            && self.cols[col].strict_type == "INTEGER"
            && !(inline && desc)
        {
            self.rowid_alias = Some(col);
            self.alias_desc = desc;
            self.alias_conflict = conflict;
            self.autoincrement = auto;
            return Some(());
        }
        self.raw.push(RawConstraint { key, primary: true, conflict });
        (!auto).then_some(())
    }

    fn column(&mut self, c: &mut Cur, enc: Encoding, strict: bool) -> Option<()> {
        let index = self.cols.len();
        let name = c.name()?.to_string();
        if index >= MAX_COLUMNS || self.col(&name).is_some() {
            return None;
        }
        let ty = column_type(c)?;
        if strict && ty.dropped {
            return None;
        }
        let ColumnType { name: ty, dropped, some } = ty;
        let affinity = match ty.to_ascii_uppercase().as_str() {
            // But '' is a type like any unknown one.
            "" if !some => Affinity::Blob,
            "ANY" if strict => Affinity::Blob,
            _ => Affinity::of_type(&ty),
        };
        self.cols.push(Column {
            name,
            affinity,
            coll: Coll::Binary,
            not_null: false,
            default: Default::Value(Val::Null),
            generated: Generated::No,
            expr: None,
            certain: true,
            // For "INTEGER" x, SQLite shows INTEGER, but does not treat it as such.
            strict_type: if dropped { String::new() } else { ty.to_ascii_uppercase() },
            stored: None,
        });
        let mut has_default = false;
        loop {
            if c.kw("constraint") {
                c.name()?;
            } else if c.kw("primary") {
                c.need(&["key"])?;
                let desc = c.kw("desc");
                if !desc {
                    c.kw("asc");
                }
                let conflict = conflict(c)?;
                let auto = c.kw("autoincrement");
                self.primary_key(vec![RawPart { col: index, coll: None, desc }], true, conflict, auto)?;
            } else if deferrable(c)? {
            } else if c.kw("not") {
                c.need(&["null"])?;
                conflict(c)?;
                self.cols[index].not_null = true;
            } else if c.kw("null") {
                conflict(c)?;
            } else if c.kw("unique") {
                let conflict = conflict(c)?;
                self.raw.push(RawConstraint {
                    key: vec![RawPart { col: index, coll: None, desc: false }],
                    primary: false,
                    conflict,
                });
            } else if c.kw("check") {
                self.checks.push(Ast::parens(c)?);
            } else if c.kw("default") {
                has_default = true;
                self.cols[index].default = default(c, affinity, enc)?;
            } else if c.kw("collate") {
                self.cols[index].coll = Coll::from_name(c.next()?.plain_name()?);
            } else if c.kw("references") {
                self.foreign.push(references(c, vec![index])?);
            } else if c.at("generated") || c.at("as") {
                if c.kw("generated") {
                    c.need(&["always"])?;
                }
                c.need(&["as"])?;
                let e = Ast::parens(c)?;
                let kind = match c.one_of(&["virtual", "stored"]) {
                    Some(1) => Generated::Stored,
                    _ => Generated::Virtual,
                };
                if self.cols[index].generated != Generated::No {
                    return None;
                }
                self.cols[index].generated = kind;
                self.generated.push((index, e));
            } else {
                break;
            }
        }
        (!has_default || self.cols[index].generated == Generated::No).then_some(())
    }

    fn key(&self, list: Vec<(Ast, bool)>, primary: bool) -> Option<Vec<RawPart>> {
        list.into_iter()
            .map(|(e, desc)| {
                if !primary && e.is_hidden_string() {
                    return None;
                }
                let (e, coll) = e.key_part();
                Some(RawPart { col: self.col(key_name(e)?)?, coll: coll.map(Coll::from_name), desc })
            })
            .collect()
    }

    fn constraint(&mut self, c: &mut Cur) -> Option<()> {
        if c.kw("constraint") {
            c.name()?;
        } else if c.kw("primary") {
            c.need(&["key"])?;
            c.need_sym("(")?;
            let list = sort_list(c)?;
            let auto = c.kw("autoincrement");
            c.need_sym(")")?;
            let key = self.key(list, true)?;
            let conflict = conflict(c)?;
            self.primary_key(key, false, conflict, auto)?;
        } else if c.kw("unique") {
            c.need_sym("(")?;
            let key = self.key(sort_list(c)?, false)?;
            c.need_sym(")")?;
            let conflict = conflict(c)?;
            self.raw.push(RawConstraint { key, primary: false, conflict });
        } else if c.kw("check") {
            self.checks.push(Ast::parens(c)?);
            conflict(c)?;
        } else if c.kw("foreign") {
            c.need(&["key"])?;
            let from = names(c)?;
            c.need(&["references"])?;
            let from = from.iter().map(|n| self.col(n)).collect::<Option<_>>()?;
            self.foreign.push(references(c, from)?);
            deferrable(c)?;
        } else {
            return None;
        }
        Some(())
    }
}

fn default(c: &mut Cur, aff: Affinity, enc: Encoding) -> Option<Default> {
    let e = if c.at_sym("(") {
        let e = Ast::parens(c)?;
        if !e.is_constant() {
            return None;
        }
        e
    } else if let Some(Tok::Id(n, q)) = c.peek()
        && !["null", "current_date", "current_time", "current_timestamp"].iter().any(|w| c.at(w))
    {
        // DEFAULT name means the string 'name'.
        c.name()?;
        if *q == Quote::None && is_join_word(n) {
            return None;
        }
        let e = Ast::Name(n.clone(), *q);
        if e.is_constant() { e } else { Ast::Str(n.clone()) }
    } else {
        Ast::signed_term(c)?
    };
    // SQLite only computes simple ones. ALTER TABLE does not add columns with any other.
    Some(match e.default_value(aff, enc) {
        Err(_) => Default::Unknown,
        Ok(Some(Val::Int(i))) if aff == Affinity::Real => Default::Value(Val::Real(i as f64)),
        Ok(v) => Default::Value(v.unwrap_or(Val::Null)),
    })
}

/// Limits for columns that are computed from others that are computed, and so on.
const MAX_HEIGHT: usize = 1000;
const MAX_NODES: usize = 10_000;

#[derive(Clone, Copy)]
struct Cost {
    certain: bool,
    /// Of the expression, with those of other columns in it.
    height: usize,
    nodes: usize,
}

#[derive(Clone, Copy)]
enum Known {
    No,
    /// Being computed.
    Soon,
    Yes(Cost),
}

impl Table {
    pub fn primary(&self) -> Option<&Constraint> {
        self.constraints.iter().find(|c| c.primary)
    }

    fn resolver(&self, enc: Encoding) -> impl Fn(&Ast, Place) -> Option<Expr> + '_ {
        let info = |c: &Column| ColInfo { name: c.name.clone(), affinity: c.affinity, coll: c.coll.clone() };
        let cols: Vec<_> = self.cols.iter().map(info).collect();
        move |a, place| {
            a.resolve(&Scope {
                table: &self.name,
                cols: &cols,
                rowid: !self.without_rowid,
                rowid_alias: self.rowid_alias,
                place,
                enc,
            })
        }
    }

    /// `desc_ok` is false for the legacy file format, which ignores DESC in indexes.
    pub fn parse(sql: &str, enc: Encoding, desc_ok: bool) -> Option<Table> {
        let t = tokenize(sql);
        // SQLite insists on these letters coming first, without a space or comment.
        sql.get(..2).filter(|s| s.eq_ignore_ascii_case("cr"))?;
        let mut c = Cur::new(&t);
        c.need(&["create"])?;
        let _ = c.kw("temp") || c.kw("temporary");
        c.need(&["table"])?;
        if_not_exists(&mut c)?;
        let name = c.name()?.to_string();
        c.need_sym("(")?;
        // STRICT affects the columns but follows them.
        let strict = t.iter().rev().take_while(|t| !t.is_sym(")")).any(|t| t.is_kw("strict"));

        let mut b = Builder::new();
        b.column(&mut c, enc, strict)?;
        while c.sym(",") {
            if ["constraint", "primary", "unique", "check", "foreign"].iter().any(|w| c.at(w)) {
                b.constraint(&mut c)?;
                while !c.at_sym(")") {
                    // Commas between constraints are optional.
                    c.sym(",");
                    b.constraint(&mut c)?;
                }
                break;
            }
            b.column(&mut c, enc, strict)?;
        }
        c.need_sym(")")?;
        let (mut without_rowid, mut is_strict) = (false, false);
        while c.end().is_none() {
            c.sym(",");
            if c.kw("without") {
                c.need(&["rowid"])?;
                without_rowid = true;
            } else {
                c.need(&["strict"])?;
                is_strict = true;
            }
            if c.end().is_none() && !c.at_sym(",") {
                return None;
            }
        }
        if is_strict != strict || b.cols.iter().all(|c| c.generated != Generated::No) {
            return None;
        }

        let mut table = Table {
            name,
            cols: b.cols,
            rowid_alias: b.rowid_alias,
            without_rowid,
            autoincrement: b.autoincrement,
            strict,
            constraints: vec![],
            checks: vec![],
            foreign: b.foreign,
            unknown_functions: vec![],
        };
        let mut raw = b.raw;
        if without_rowid {
            if b.autoincrement {
                return None;
            }
            if let Some(col) = table.rowid_alias.take() {
                let key = vec![RawPart { col, coll: None, desc: b.alias_desc }];
                raw.push(RawConstraint { key, primary: true, conflict: b.alias_conflict });
            }
        }
        for r in raw {
            let key: Vec<KeyPart> = r.key.into_iter().map(|p| table.key_part(p, desc_ok)).collect();
            // An identical constraint reuses the existing index.
            let same = |c: &&mut Constraint| c.key.len() == key.len() && c.key.iter().zip(&key).all(|(a, b)| a.same(b));
            match table.constraints.iter_mut().find(same) {
                Some(c) => {
                    if r.conflict.is_some() && c.conflict.is_some() && r.conflict != c.conflict {
                        return None;
                    }
                    c.conflict = c.conflict.or(r.conflict);
                    c.primary |= r.primary;
                }
                None => table.constraints.push(Constraint { key, primary: r.primary, conflict: r.conflict }),
            }
        }
        if without_rowid {
            let pk = table.constraints.iter_mut().find(|c| c.primary)?;
            let mut out: Vec<KeyPart> = vec![];
            for k in pk.key.drain(..) {
                if !out.iter().any(|o| o.same(&k)) {
                    out.push(k);
                }
            }
            pk.key = out;
        }
        for c in b.pk_cols.into_iter().flatten() {
            if table.cols[c].generated != Generated::No {
                return None;
            }
            if (without_rowid || strict) && Some(c) != table.rowid_alias {
                table.cols[c].not_null = true;
            }
        }
        table.place_columns();
        const STRICT_TYPES: [&str; 6] = ["INT", "INTEGER", "REAL", "TEXT", "BLOB", "ANY"];
        if strict && !table.cols.iter().all(|c| STRICT_TYPES.contains(&c.strict_type.as_str())) {
            return None;
        }

        let resolve = table.resolver(enc);
        let checks: Option<Vec<Expr>> = b.checks.iter().map(|a| resolve(a, Place::Check)).collect();
        let checks = checks?;
        let generated: Option<Vec<Expr>> = b.generated.iter().map(|(_, a)| resolve(a, Place::Generated)).collect();
        let generated = generated?;
        drop(resolve);
        let all = checks.iter().chain(&generated);
        table.unknown_functions = all.filter_map(|e| e.unknown_function().map(str::to_string)).collect();
        table.checks = checks;
        for ((i, _), e) in b.generated.iter().zip(generated) {
            if table.cols[*i].generated == Generated::Virtual {
                table.cols[*i].expr = Some(e);
            }
        }
        let mut known = vec![Known::No; table.cols.len()];
        for i in 0..table.cols.len() {
            table.cols[i].certain = table.depends(i, &mut known)?.certain;
        }
        Some(table)
    }

    /// What it takes to compute a column. `None` if it depends on itself, or on too many others.
    fn depends(&self, col: usize, known: &mut [Known]) -> Option<Cost> {
        let Some(e) = &self.cols[col].expr else { return Some(Cost { certain: true, height: 0, nodes: 0 }) };
        match known[col] {
            Known::Yes(c) => return Some(c),
            Known::Soon => return None,
            Known::No => known[col] = Known::Soon,
        }
        let mut uses = vec![];
        e.columns(&mut uses);
        let (own, nodes) = e.extent();
        let mut c = Cost { certain: e.is_certain(&|_| true), height: own, nodes };
        for u in uses {
            let other = self.depends(u, known)?;
            c.certain &= other.certain;
            c.height = c.height.max(own + other.height);
            c.nodes += other.nodes;
            // SQLite gives up, too, but not always at the same point.
            if c.height > MAX_HEIGHT || c.nodes > MAX_NODES {
                return None;
            }
        }
        known[col] = Known::Yes(c);
        Some(c)
    }

    fn key_part(&self, p: RawPart, desc_ok: bool) -> KeyPart {
        KeyPart {
            key: Key::Col(p.col),
            coll: p.coll.unwrap_or_else(|| self.cols[p.col].coll.clone()),
            desc: p.desc && desc_ok,
        }
    }

    /// WITHOUT ROWID records start with the primary key; others are in declaration order.
    fn place_columns(&mut self) {
        let mut next = 0;
        if self.without_rowid
            && let Some(pk) = self.constraints.iter().find(|c| c.primary)
        {
            // A column listed twice, with different collations, is also stored twice.
            for (i, k) in pk.key.iter().enumerate() {
                if let Some(c) = k.col() {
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
        let t = tokenize(sql);
        sql.get(..2).filter(|s| s.eq_ignore_ascii_case("cr"))?;
        let mut c = Cur::new(&t);
        c.need(&["create"])?;
        let unique = c.kw("unique");
        c.need(&["index"])?;
        if_not_exists(&mut c)?;
        let name = c.name()?.to_string();
        c.need(&["on"])?;
        let on = c.name()?.to_string();
        c.need_sym("(")?;
        let list = sort_list(&mut c)?;
        c.need_sym(")")?;
        let resolve = self.resolver(enc);
        let filter = if c.kw("where") { Some(resolve(&Ast::parse(&mut c)?, Place::PartialIndex)?) } else { None };
        c.end()?;
        let mut key = vec![];
        for (e, desc) in list {
            let hidden = e.is_hidden_string();
            let (e, coll) = e.key_part();
            let coll = coll.map(Coll::from_name);
            // A lone string stands for a column here, never for its text.
            let expr = match e {
                Ast::Str(n) if !hidden => Ast::Name(n.clone(), Quote::Other),
                e => e.clone(),
            };
            key.push(match resolve(&expr, Place::IndexKey)? {
                Expr::Col(col) => self.key_part(RawPart { col, coll, desc }, desc_ok),
                e => KeyPart { key: Key::Expr(e), coll: coll.unwrap_or(Coll::Binary), desc: desc && desc_ok },
            });
        }
        Some(Index { name, table: on, key, unique, filter })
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
        assert_eq!(t.checks.len(), 1);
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
        assert!(i.unique && i.filter.is_some());
        assert_eq!(i.key.iter().map(|k| k.col()).collect::<Vec<_>>(), [Some(1), Some(0), None, Some(2)]);
        assert!(i.key[0].desc && i.key[0].coll == Coll::NoCase);
    }
}
