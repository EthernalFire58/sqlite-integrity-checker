//! Syntax of views and triggers. SQLite refuses to open a database in which one of them does
//! not parse, so it matters here, but nothing about their meaning does.

use crate::expr::{Ast, NESTING};
use crate::schema::{conflict_action, if_not_exists, names};
use crate::sql::{Cur, Tok, tokenize};

/// Limits of SQLite: tables after FROM, and terms of UNION and the like.
const MAX_TABLES: usize = 200;
const MAX_TERMS: usize = 500;

pub struct Trigger {
    pub name: String,
    pub table: String,
    pub instead: bool,
}

fn create(c: &mut Cur, what: &str) -> Option<()> {
    c.need(&["create"])?;
    let _ = c.kw("temp") || c.kw("temporary");
    c.need(&[what])?;
    if_not_exists(c)
}

/// The name of the view that `sql` creates.
pub fn view(sql: &str) -> Option<String> {
    sql.get(..2).filter(|s| s.eq_ignore_ascii_case("cr"))?;
    let t = tokenize(sql);
    let mut c = Cur::new(&t);
    create(&mut c, "view")?;
    let name = c.name()?.to_string();
    if c.at_sym("(") {
        names(&mut c)?;
    }
    c.need(&["as"])?;
    select(&mut c, 0)?;
    c.end()?;
    // Parameters have no meaning here, and are refused in views.
    (!t[..c.i].iter().any(|t| matches!(t, Tok::Var(_)))).then_some(name)
}

pub fn trigger(sql: &str) -> Option<Trigger> {
    sql.get(..2).filter(|s| s.eq_ignore_ascii_case("cr"))?;
    let t = tokenize(sql);
    let mut c = Cur::new(&t);
    let c = &mut c;
    create(c, "trigger")?;
    let name = c.name()?.to_string();
    let instead = c.kw("instead");
    if instead {
        c.need(&["of"])?;
    } else {
        let _ = c.kw("before") || c.kw("after");
    }
    if c.one_of(&["delete", "insert", "update"])? == 2 && c.kw("of") {
        id_list(c)?;
    }
    c.need(&["on"])?;
    let mut table = c.name()?;
    if c.sym(".") {
        // SQLite ignores the database here, because it once allowed any.
        table = c.name()?;
    }
    if c.kw("for") {
        c.need(&["each", "row"])?;
    }
    if c.kw("when") {
        Ast::parse(c)?;
    }
    c.need(&["begin"])?;
    loop {
        command(c)?;
        c.need_sym(";")?;
        if c.kw("end") {
            c.end()?;
            return Some(Trigger { name, table: table.to_string(), instead });
        }
    }
}

fn command(c: &mut Cur) -> Option<()> {
    let insert = c.kw("insert");
    if insert || c.kw("replace") {
        if insert && c.kw("or") {
            conflict_action(c)?;
        }
        c.need(&["into"])?;
        target(c)?;
        if c.sym("(") {
            id_list(c)?;
            c.need_sym(")")?;
        }
        select(c, 0)?;
        return upsert(c);
    }
    if c.kw("update") {
        if c.kw("or") {
            conflict_action(c)?;
        }
        target(c)?;
        assignments(c)?;
        if c.kw("from") {
            tables(c, 0)?;
        }
        return filter(c);
    }
    if c.kw("delete") {
        c.need(&["from"])?;
        target(c)?;
        return filter(c);
    }
    select(c, 0)
}

fn filter(c: &mut Cur) -> Option<()> {
    if c.kw("where") {
        Ast::parse(c)?;
    }
    Some(())
}

/// The table to change. In triggers, SQLite allows neither the name of a database nor INDEXED BY.
fn target(c: &mut Cur) -> Option<()> {
    c.name()?;
    if c.kw("as") {
        c.name()?;
    }
    Some(())
}

fn indexed(c: &mut Cur) -> Option<()> {
    if c.kw("indexed") {
        c.need(&["by"])?;
        c.name()?;
    } else if c.at("not") {
        c.need(&["not", "indexed"])?;
    }
    Some(())
}

fn id_list(c: &mut Cur) -> Option<()> {
    c.name()?;
    while c.sym(",") {
        c.name()?;
    }
    Some(())
}

/// `SET column = expr, (columns) = expr, ...`
fn assignments(c: &mut Cur) -> Option<()> {
    c.need(&["set"])?;
    loop {
        let from = c.i;
        let list = c.sym("(");
        if list {
            id_list(c)?;
            c.need_sym(")")?;
        } else {
            c.name()?;
        }
        // Names, commas and parentheses.
        let names = (c.i - from) / 2;
        if !c.sym("=") {
            c.need_sym("==")?;
        }
        match Ast::parse(c)? {
            _ if !list => {}
            Ast::Query => {}
            Ast::Vector(v) if v.len() == names => {}
            Ast::Vector(_) => return None,
            _ if names == 1 => {}
            _ => return None,
        }
        if !c.sym(",") {
            return Some(());
        }
    }
}

fn upsert(c: &mut Cur) -> Option<()> {
    let mut n = 0;
    while c.kw("on") {
        // For SQLite, each is nested in the one before.
        n += 1;
        if n > NESTING {
            return None;
        }
        c.need(&["conflict"])?;
        let any = !c.sym("(");
        if !any {
            sort_list(c, 0)?;
            c.need_sym(")")?;
            filter(c)?;
        }
        c.need(&["do"])?;
        if !c.kw("nothing") {
            c.need(&["update"])?;
            assignments(c)?;
            filter(c)?;
        }
        if any {
            break;
        }
    }
    Some(())
}

fn exprs(c: &mut Cur, depth: u32) -> Option<()> {
    Ast::nested(c, depth)?;
    while c.sym(",") {
        Ast::nested(c, depth)?;
    }
    Some(())
}

/// The list after ORDER BY, where NULLS FIRST is allowed. Returns its length.
pub fn sort_list(c: &mut Cur, depth: u32) -> Option<usize> {
    for n in 1.. {
        Ast::nested(c, depth)?;
        let _ = c.kw("asc") || c.kw("desc");
        if c.kw("nulls") {
            c.one_of(&["first", "last"])?;
        }
        if !c.sym(",") {
            return Some(n);
        }
    }
    None
}

/// Whether a subquery starts here.
pub fn at_select(c: &Cur) -> bool {
    c.at("select") || c.at("values") || c.at("with")
}

pub fn select(c: &mut Cur, depth: u32) -> Option<()> {
    if c.kw("with") {
        c.kw("recursive");
        let mut seen: Vec<String> = vec![];
        loop {
            let name = c.name()?.to_ascii_lowercase();
            if seen.contains(&name) {
                return None;
            }
            seen.push(name);
            if c.at_sym("(") {
                names(c)?;
            }
            c.need(&["as"])?;
            if c.kw("not") {
                c.need(&["materialized"])?;
            } else {
                c.kw("materialized");
            }
            subquery(c, depth)?;
            if !c.sym(",") {
                break;
            }
        }
    }
    let mut terms = 0;
    loop {
        let arm = one_select(c, depth)?;
        let first = terms == 0;
        // Several rows of VALUES are a query of their own, but not at the beginning.
        terms += if first { arm.rows.unwrap_or(1) } else { 1 };
        match c.one_of(&["union", "except", "intersect"]) {
            // SQLite does not count if the last term is VALUES.
            None => {
                let counts = !arm.rows.is_some_and(|n| first || n == 1);
                return (!counts || terms <= MAX_TERMS).then_some(());
            }
            // ORDER BY and LIMIT belong at the very end.
            Some(_) if arm.ordered => return None,
            Some(op) => {
                if op == 0 {
                    c.kw("all");
                }
            }
        }
    }
}

/// What `select` must know about each of its terms.
struct Arm {
    /// It ended with ORDER BY or LIMIT.
    ordered: bool,
    /// The number of rows after VALUES.
    rows: Option<usize>,
}

/// `( select )`
pub fn subquery(c: &mut Cur, depth: u32) -> Option<()> {
    c.need_sym("(")?;
    select(c, Ast::deeper(depth)?)?;
    c.need_sym(")")
}

fn one_select(c: &mut Cur, depth: u32) -> Option<Arm> {
    if c.kw("values") {
        for n in 1.. {
            c.need_sym("(")?;
            exprs(c, depth)?;
            c.need_sym(")")?;
            if !c.sym(",") {
                return Some(Arm { ordered: false, rows: Some(n) });
            }
        }
    }
    c.need(&["select"])?;
    let _ = c.kw("distinct") || c.kw("all");
    loop {
        if !c.sym("*") {
            let special = ["raise", "cast", "current_date", "current_time", "current_timestamp"];
            if c.peek()?.name().is_some()
                && !special.iter().any(|w| c.at(w))
                && c.peek2().is_some_and(|t| t.is_sym("."))
                && c.t.get(c.i + 2).is_some_and(|t| t.is_sym("*"))
            {
                c.i += 3;
            } else {
                Ast::nested(c, depth)?;
                alias(c)?;
            }
        }
        if !c.sym(",") {
            break;
        }
    }
    if c.kw("from") {
        tables(c, depth)?;
    }
    if c.kw("where") {
        Ast::nested(c, depth)?;
    }
    if c.kw("group") {
        c.need(&["by"])?;
        exprs(c, depth)?;
    }
    if c.kw("having") {
        Ast::nested(c, depth)?;
    }
    if at_window(c) {
        c.i += 1;
        let mut known: Vec<(&str, Window)> = vec![];
        loop {
            let name = c.name()?;
            c.need(&["as"])?;
            c.need_sym("(")?;
            let mut w = window(c, depth)?;
            // Building on a later one is an error, or none, depending on the version of SQLite.
            if let (Some(base), false) = (w.base, known.is_empty()) {
                let (_, b) = known.iter().rev().find(|(n, _)| n.eq_ignore_ascii_case(base))?;
                if w.partition || (b.order && w.order) || b.frame {
                    return None;
                }
                w.order |= b.order;
            }
            known.push((name, w));
            if !c.sym(",") {
                break;
            }
        }
    }
    let ordered = c.kw("order");
    if ordered {
        c.need(&["by"])?;
        sort_list(c, depth)?;
    }
    let limited = c.kw("limit");
    if limited {
        Ast::nested(c, depth)?;
        if c.kw("offset") || c.sym(",") {
            Ast::nested(c, depth)?;
        }
    }
    Some(Arm { ordered: ordered || limited, rows: None })
}

/// Whether OVER and WINDOW are keywords before this. FILTER and INDEXED are names in most places, but
/// not here.
fn names_window(t: &Tok) -> bool {
    t.name().is_some() && !t.is_kw("filter") && !t.is_kw("indexed")
}

/// WINDOW is a keyword only where it can start the clause of that name.
fn at_window(c: &Cur) -> bool {
    c.at("window") && c.peek2().is_some_and(names_window) && c.t.get(c.i + 2).is_some_and(|t| t.is_kw("as"))
}

fn alias(c: &mut Cur) -> Option<()> {
    if c.kw("as") {
        c.name()?;
    } else if !at_window(c) && c.peek().is_some_and(|t| t.plain_name().is_some()) {
        c.i += 1;
    }
    Some(())
}

/// The name of a table, perhaps with that of its database.
pub fn table<'t>(c: &mut Cur<'t>) -> Option<&'t str> {
    let name = c.name()?;
    if !c.sym(".") {
        return Some(name);
    }
    // Other databases cannot be meant: this one stands alone.
    name.eq_ignore_ascii_case("main").then_some(())?;
    c.name()
}

fn tables(c: &mut Cur, depth: u32) -> Option<()> {
    for n in 1..=MAX_TABLES {
        if c.at_sym("(") {
            c.i += 1;
            let depth = Ast::deeper(depth)?;
            if at_select(c) {
                select(c, depth)?
            } else {
                tables(c, depth)?
            }
            c.need_sym(")")?;
            alias(c)?;
        } else {
            table(c)?;
            if c.sym("(") {
                if !c.sym(")") {
                    exprs(c, depth)?;
                    c.need_sym(")")?;
                }
                alias(c)?;
            } else {
                alias(c)?;
                indexed(c)?;
            }
        }
        let on = c.kw("on");
        if on {
            Ast::nested(c, depth)?;
        }
        let using = !on && c.kw("using");
        if using {
            c.need_sym("(")?;
            id_list(c)?;
            c.need_sym(")")?;
        }
        if n == 1 && (on || using) {
            return None;
        }
        if c.sym(",") || c.kw("join") {
            continue;
        }
        let kinds = ["natural", "left", "right", "full", "inner", "cross", "outer"];
        let mut used = [false; 7];
        let mut words = 0;
        while let Some(k) = c.one_of(&kinds) {
            used[k] = true;
            words += 1;
        }
        if words == 0 {
            return Some(());
        }
        let [_, left, right, full, inner, cross, outer] = used;
        let sided = left || right || full;
        if words > 3 || ((inner || cross) && (sided || outer)) || (outer && !sided) {
            return None;
        }
        c.need(&["join"])?;
    }
    None
}

struct Window<'t> {
    base: Option<&'t str>,
    partition: bool,
    order: bool,
    frame: bool,
}

/// The inside of a window definition, up to and including the closing parenthesis.
fn window<'t>(c: &mut Cur<'t>, depth: u32) -> Option<Window<'t>> {
    let frame = ["range", "rows", "groups"];
    let mut w = Window { base: None, partition: false, order: false, frame: false };
    if !c.at("partition") && !c.at("order") && !frame.iter().any(|f| c.at(f)) && !c.at_sym(")") {
        w.base = Some(c.name()?);
    }
    w.partition = c.kw("partition");
    if w.partition {
        c.need(&["by"])?;
        exprs(c, depth)?;
    }
    w.order = c.kw("order");
    if w.order {
        c.need(&["by"])?;
        sort_list(c, depth)?;
    }
    w.frame = c.one_of(&frame).is_some();
    if w.frame {
        let between = c.kw("between");
        let start = bound(c, depth)?;
        let mut end = 2;
        if between {
            c.need(&["and"])?;
            end = bound(c, depth)?;
        }
        // Unbounded preceding, preceding, current, following, unbounded following.
        if start == 4 || end == 0 || (start >= 2 && end == 1) || (start == 3 && end == 2) {
            return None;
        }
        if c.kw("exclude") {
            match c.one_of(&["no", "current", "group", "ties"])? {
                0 => c.need(&["others"])?,
                1 => c.need(&["row"])?,
                _ => {}
            }
        }
    }
    c.need_sym(")")?;
    Some(w)
}

fn bound(c: &mut Cur, depth: u32) -> Option<u8> {
    if c.kw("current") {
        c.need(&["row"])?;
        return Some(2);
    }
    let unbounded = c.kw("unbounded");
    if !unbounded {
        Ast::nested(c, depth)?;
    }
    Some(match (c.one_of(&["preceding", "following"])?, unbounded) {
        (0, true) => 0,
        (0, false) => 1,
        (_, false) => 3,
        (_, true) => 4,
    })
}

/// What may follow the arguments of a function: FILTER and OVER.
pub fn filter_over(c: &mut Cur, distinct: bool, ordered: bool, depth: u32) -> Option<bool> {
    let filter = c.at("filter") && c.peek2().is_some_and(|t| t.is_sym("("));
    if filter {
        c.i += 2;
        c.need(&["where"])?;
        Ast::nested(c, depth)?;
        c.need_sym(")")?;
    }
    let next = c.peek2().is_some_and(|t| t.is_sym("(") || names_window(t));
    if !(c.at("over") && next) {
        return Some(filter);
    }
    c.i += 1;
    if c.sym("(") {
        window(c, depth)?;
    } else {
        c.name()?;
    }
    (!distinct && !ordered).then_some(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn views() {
        for body in [
            "SELECT * FROM t",
            "SELECT DISTINCT a.*, b x, 'c' AS 'y' FROM main.a AS q NATURAL LEFT OUTER JOIN b USING (x, y), c INDEXED BY i",
            "WITH RECURSIVE a(x) AS (VALUES (1), (2) UNION ALL SELECT x + 1 FROM a), b AS NOT MATERIALIZED (SELECT 1) SELECT 1",
            "SELECT count(DISTINCT a), sum(b) FILTER (WHERE c) OVER w, rank() OVER (PARTITION BY a ORDER BY b NULLS LAST \
             ROWS BETWEEN 1 PRECEDING AND CURRENT ROW EXCLUDE NO OTHERS) FROM t WINDOW w AS (ORDER BY x), v AS (w)",
            "SELECT 1 WHERE EXISTS (SELECT 1) AND a IN (SELECT 2) AND b NOT IN t AND (SELECT 3) > 2 LIMIT 1 OFFSET 2",
            "SELECT 1 WINDOW a AS (PARTITION BY 1), b AS (A ORDER BY 2), c AS (b ROWS 1 PRECEDING)",
            "SELECT a FROM (b JOIN c ON b.x = c.x) window GROUP BY 1, 2 HAVING max(a) ORDER BY a DESC, b",
            "SELECT string_agg(a, ',' ORDER BY b) FROM json_each('[]')",
        ] {
            assert_eq!(view(&format!("CREATE VIEW v(a, b) AS {body}")).as_deref(), Some("v"), "{body}");
        }
        for body in [
            "",
            "SELECT",
            "SELECT FROM t",
            "SELECT a b c FROM t",
            "SELECT 1 ORDER BY 1 UNION SELECT 2",
            "SELECT * FROM",
            "SELECT * FROM a ON x JOIN b",
            "SELECT * FROM a OUTER JOIN b",
            "SELECT * FROM a INNER LEFT JOIN b",
            "SELECT ?1",
            "SELECT 1 LIMIT",
            "SELECT * FROM other.t",
            "WITH a AS (SELECT 1), A AS (SELECT 2) SELECT 1",
            "SELECT 1 GROUP 2",
            "SELECT sum(DISTINCT a) OVER ()",
            "SELECT sum(a) OVER (ROWS 1 FOLLOWING)",
            "SELECT 1) SELECT (2",
            "SELECT 1 WINDOW a AS (), b AS (x)",
            "SELECT 1 WINDOW a AS (), b AS (a PARTITION BY 1)",
            "SELECT 1 WINDOW a AS (ORDER BY 1), b AS (a ORDER BY 1)",
            "SELECT 1 WINDOW a AS (ROWS 1 PRECEDING), b AS (a)",
            "SELECT 1 WINDOW a AS (ORDER BY 1), b AS (a), c AS (b ORDER BY 1)",
        ] {
            assert!(view(&format!("CREATE VIEW v AS {body}")).is_none(), "{body}");
        }
    }

    #[test]
    fn triggers() {
        let t = trigger(
            "CREATE TRIGGER IF NOT EXISTS r INSTEAD OF UPDATE OF a, b ON main.v FOR EACH ROW WHEN new.a > old.a BEGIN \
             INSERT OR IGNORE INTO t(a) VALUES (1) ON CONFLICT (a) WHERE b DO UPDATE SET (a, b) = (1, 2), (a) = (3) WHERE c; \
             REPLACE INTO t SELECT 1; UPDATE t SET a = 1, (a, b, c) = (SELECT 1) FROM u WHERE 1; DELETE FROM t WHERE raise(ABORT, 'no'); \
             SELECT CASE WHEN 1 THEN RAISE(IGNORE) END; END",
        )
        .unwrap();
        assert!(t.name == "r" && t.table == "v" && t.instead);
        for body in [
            "",
            "SELECT 1",
            "INSERT INTO t;",
            "DELETE t;",
            "UPDATE t SET;",
            "INSERT INTO main.t VALUES (1);",
            "SELECT 1; x;",
            "UPDATE t INDEXED BY i SET a = 1;",
            "DELETE FROM t NOT INDEXED;",
            "UPDATE t SET (a, b) = 1;",
            "UPDATE t SET (a, b) = (1, 2, 3);",
            "UPDATE t SET (a) = (1, 2);",
        ] {
            assert!(trigger(&format!("CREATE TRIGGER r DELETE ON t BEGIN {body} END")).is_none(), "{body}");
        }
    }
}
