//! Which part of the explained statement a plan node stands for (issue #41),
//! so clicking a frame of the plan's flame graph can select that text in the
//! editor.
//!
//! Postgres reports no source positions in `EXPLAIN`, in any format, so this
//! is a reconstruction: the statement is parsed with `libpg_query` (through
//! `pgls_query`) and each node is matched to the syntax it most likely came
//! from, by what the plan *does* name.
//!
//! - A scan (`Relation Name` + `Alias`, also a CTE or function scan) is the
//!   `FROM` item with that alias — reliable, since the alias is unique per
//!   query level and `EXPLAIN` renames repeats to `alias_1`, `alias_2`, … in
//!   range-table order, which is source order for the plain cases.
//! - A join is the span of its two inputs, carried on through its `ON`/`USING`
//!   clause up to the next clause at the same level.
//! - `Sort`, `Group`, a grouped `Aggregate`, `Limit` and `Unique` are their
//!   `ORDER BY`, `GROUP BY`, `LIMIT` and `DISTINCT`, found at the level of the
//!   rows they consume.
//! - A sub-plan (`SubPlan n`, `InitPlan n`, a `Subquery Scan`) is the
//!   parenthesised sub-select around its own rows; a CTE's plan (`CTE name`)
//!   is the CTE's definition.
//! - Anything else (`Hash`, `Materialize`, `Gather`, `Append`, a plain
//!   `Aggregate`, …) spans its inputs, and a node with no inputs of its own
//!   (`Bitmap Index Scan`) inherits its parent's.
//!
//! What cannot be found is `None` rather than a guess: tables that came from
//! an inlined view, or nodes over a statement that does not parse.
//!
//! `libpg_query` reports where a node *starts* only; where a span ends is read
//! off the statement's tokens.

use std::ops::Range;

use pgls_query::NodeRef;
use serde_json::Value;

/// One token of the statement, with the paren level it sits at.
struct Token {
    start: usize,
    end: usize,
    /// The token's text, lowercased, for keyword comparisons.
    word: String,
    /// How many parens enclose it. A paren itself counts at the level outside.
    depth: usize,
    /// Index of the `(` token enclosing it, if any.
    group: Option<usize>,
}

/// A `FROM` item a scan can be matched to.
struct Item {
    /// What the plan calls the scanned thing: a relation's or CTE's name, or
    /// a function's.
    name: String,
    /// What `EXPLAIN` reports as `Alias`: the alias written, else the name.
    alias: String,
    span: Range<usize>,
}

/// The parsed statement, ready to answer where each plan node came from.
pub struct Locator {
    tokens: Vec<Token>,
    items: Vec<Item>,
    /// `WITH name AS (…)` definitions, by name.
    ctes: Vec<(String, Range<usize>)>,
}

/// Clause keywords that end a join's `ON` condition.
const JOIN_STOPS: &[&str] = &[
    "join",
    "inner",
    "left",
    "right",
    "full",
    "cross",
    "natural",
    "where",
    "group",
    "having",
    "window",
    "order",
    "limit",
    "offset",
    "fetch",
    "union",
    "intersect",
    "except",
    "returning",
    "for",
    ",",
    ";",
];

/// Clause keywords that end an `ORDER BY`, `GROUP BY`, `LIMIT`, … clause.
const CLAUSE_STOPS: &[&str] = &[
    "where",
    "group",
    "having",
    "window",
    "order",
    "limit",
    "offset",
    "fetch",
    "union",
    "intersect",
    "except",
    "returning",
    "for",
    ";",
];

impl Locator {
    /// Parse `sql`. `None` when it does not parse, in which case no node has
    /// a source.
    pub fn new(sql: &str) -> Option<Self> {
        let parsed = pgls_query::parse(sql).ok()?;
        let tokens = tokens(sql)?;
        let mut locator = Self {
            tokens,
            items: Vec::new(),
            ctes: Vec::new(),
        };
        for stmt in parsed.stmts() {
            for node in stmt.iter() {
                locator.collect(node);
            }
        }
        locator.items.sort_by_key(|item| item.span.start);
        Some(locator)
    }

    fn collect(&mut self, node: NodeRef<'_>) {
        match node {
            NodeRef::RangeVar(var) => {
                let Ok(start) = usize::try_from(var.location) else {
                    return;
                };
                let alias = var.alias.as_ref().map(|a| a.aliasname.clone());
                let end = self.name_end(start, alias.is_some());
                self.items.push(Item {
                    name: var.relname.clone(),
                    alias: alias.unwrap_or_else(|| var.relname.clone()),
                    span: start..end,
                });
            }
            NodeRef::RangeFunction(function) => {
                let calls = function
                    .functions
                    .iter()
                    .filter_map(|f| f.node.as_ref())
                    .flat_map(pgls_query::NodeEnum::iter);
                for call in calls {
                    let NodeRef::FuncCall(call) = call else {
                        continue;
                    };
                    let Some(name) =
                        call.funcname
                            .last()
                            .and_then(|n| n.node.as_ref())
                            .and_then(|n| match n {
                                pgls_query::NodeEnum::String(s) => Some(s.sval.clone()),
                                _ => None,
                            })
                    else {
                        continue;
                    };
                    let Ok(start) = usize::try_from(call.location) else {
                        continue;
                    };
                    let alias = function.alias.as_ref().map(|a| a.aliasname.clone());
                    let end = self.call_end(start, alias.is_some());
                    self.items.push(Item {
                        alias: alias.unwrap_or_else(|| name.clone()),
                        name,
                        span: start..end,
                    });
                    // A `ROWS FROM (…)` of several functions is one scan; the
                    // first call stands for it.
                    break;
                }
            }
            NodeRef::CommonTableExpr(cte) => {
                if let Ok(start) = usize::try_from(cte.location)
                    && let Some(end) = self.cte_end(start)
                {
                    self.ctes.push((cte.ctename.clone(), start..end));
                }
            }
            _ => {}
        }
    }

    /// Where every node of the plan tree `plan` came from, in the order
    /// [`crate::plan`] builds its nodes: pre-order, children in `Plans` order.
    pub fn locate(&self, plan: &Value) -> Vec<Option<Range<usize>>> {
        let mut spans = Vec::new();
        self.walk(plan, &mut spans);
        inherit(plan, &mut spans, 0, None);
        spans
    }

    /// Fill `out` with `plan`'s span followed by its subtree's, returning the
    /// node's own span.
    fn walk(&self, plan: &Value, out: &mut Vec<Option<Range<usize>>>) -> Option<Range<usize>> {
        let at = out.len();
        out.push(None);
        let children: Vec<Option<Range<usize>>> = plan
            .get("Plans")
            .and_then(Value::as_array)
            .map_or_default(|plans| plans.iter().map(|p| self.walk(p, out)).collect());
        let inputs = children.into_iter().flatten().reduce(|a, b| union(&a, &b));
        let span = self.span_of(plan, inputs);
        out[at].clone_from(&span);
        span
    }

    fn span_of(&self, plan: &Value, inputs: Option<Range<usize>>) -> Option<Range<usize>> {
        let kind = text(plan, "Node Type").unwrap_or_default();
        let subplan = text(plan, "Subplan Name");
        if let Some(cte) = subplan.and_then(|name| name.strip_prefix("CTE ")) {
            return self.cte(cte).or(inputs);
        }
        let own = match kind {
            "Hash Join" | "Merge Join" | "Nested Loop" => {
                inputs.clone().map(|span| self.join(span))
            }
            "Sort" | "Incremental Sort" => self.clause(&["order"], inputs.as_ref()),
            "Group" => self.clause(&["group"], inputs.as_ref()),
            "Aggregate" if plan.get("Group Key").is_some() => {
                self.clause(&["group"], inputs.as_ref())
            }
            "Limit" => self.clause(&["limit", "fetch", "offset"], inputs.as_ref()),
            "Unique" => self.clause(&["distinct"], inputs.as_ref()),
            "Subquery Scan" => inputs.as_ref().and_then(|span| self.subselect(span, true)),
            _ => self.scan(plan),
        }
        .or(inputs);
        if subplan.is_some() {
            return own
                .as_ref()
                .and_then(|span| self.subselect(span, false))
                .or(own);
        }
        own
    }

    /// The `FROM` item a scan reads.
    fn scan(&self, plan: &Value) -> Option<Range<usize>> {
        let name = text(plan, "Relation Name")
            .or_else(|| text(plan, "CTE Name"))
            .or_else(|| text(plan, "Function Name"))?;
        let alias = text(plan, "Alias").unwrap_or(name);
        let named = |alias: &str| -> Vec<&Item> {
            self.items
                .iter()
                .filter(|item| item.name == name && item.alias == alias)
                .collect()
        };
        if let Some(item) = named(alias).first() {
            return Some(item.span.clone());
        }
        // `EXPLAIN` tells repeated aliases apart as `alias_1`, `alias_2`, …
        let (base, n) = alias.rsplit_once('_')?;
        let n: usize = n.parse().ok()?;
        named(base).get(n).map(|item| item.span.clone())
    }

    /// A join: its inputs, carried on through the condition after them.
    fn join(&self, inputs: Range<usize>) -> Range<usize> {
        let Some(next) = self.tokens.iter().position(|t| t.start >= inputs.end) else {
            return inputs;
        };
        let end = self.clause_end(next, JOIN_STOPS).unwrap_or(inputs.end);
        inputs.start..end.max(inputs.end)
    }

    /// The first clause headed by one of `keywords` at the level of `inputs`
    /// (or at an enclosing level, when the inputs sit in a sub-select of
    /// their own), from the keyword to the next clause.
    fn clause(&self, keywords: &[&str], inputs: Option<&Range<usize>>) -> Option<Range<usize>> {
        let from = inputs.map_or(0, |span| span.start);
        let mut group = inputs
            .and_then(|span| self.tokens.iter().position(|t| t.start >= span.start))
            .and_then(|ix| self.tokens[ix].group);
        loop {
            let found = self.tokens.iter().enumerate().find(|(_, t)| {
                t.start >= from && t.group == group && keywords.contains(&t.word.as_str())
            });
            if let Some((ix, token)) = found {
                let end = self.clause_end(ix + 1, CLAUSE_STOPS).unwrap_or(token.end);
                return Some(token.start..end.max(token.end));
            }
            group = self.tokens[group?].group;
        }
    }

    /// The parenthesised sub-select around `inner`: with a keyword just before
    /// it (`EXISTS`, `IN`, `ANY`, …), or with the alias after it when `alias`.
    fn subselect(&self, inner: &Range<usize>, alias: bool) -> Option<Range<usize>> {
        let first = self.tokens.iter().position(|t| t.start >= inner.start)?;
        let open = self.tokens[first].group?;
        let close = self.matching(open)?;
        let mut start = self.tokens[open].start;
        if !alias
            && let Some(before) = open.checked_sub(1).map(|ix| &self.tokens[ix])
            && ["exists", "in", "any", "all", "some", "array"].contains(&before.word.as_str())
        {
            start = before.start;
        }
        let mut end = self.tokens[close].end;
        if alias {
            let mut ix = close + 1;
            if self.tokens.get(ix).is_some_and(|t| t.word == "as") {
                ix += 1;
            }
            if let Some(token) = self.tokens.get(ix).filter(|t| is_name(&t.word)) {
                end = token.end;
            }
        }
        Some(start..end)
    }

    fn cte(&self, name: &str) -> Option<Range<usize>> {
        self.ctes
            .iter()
            .find(|(cte, _)| cte == name)
            .map(|(_, span)| span.clone())
    }

    /// Where a `FROM` item's name (possibly qualified) and, when it has one,
    /// its alias end.
    fn name_end(&self, start: usize, aliased: bool) -> usize {
        let Some(mut ix) = self.tokens.iter().position(|t| t.start >= start) else {
            return start;
        };
        while self.tokens.get(ix + 1).is_some_and(|t| t.word == ".") && ix + 2 < self.tokens.len() {
            ix += 2;
        }
        if aliased {
            ix = self.alias_after(ix);
        }
        self.tokens[ix].end
    }

    /// Where a function call in `FROM` ends, with its alias.
    fn call_end(&self, start: usize, aliased: bool) -> usize {
        let Some(name) = self.tokens.iter().position(|t| t.start >= start) else {
            return start;
        };
        let Some(open) = (name..self.tokens.len()).find(|&ix| self.tokens[ix].word == "(") else {
            return self.tokens[name].end;
        };
        let Some(close) = self.matching(open) else {
            return self.tokens[name].end;
        };
        let ix = if aliased {
            self.alias_after(close)
        } else {
            close
        };
        self.tokens[ix].end
    }

    /// The index of the alias following token `ix` (past an optional `AS`).
    fn alias_after(&self, ix: usize) -> usize {
        let mut next = ix + 1;
        if self.tokens.get(next).is_some_and(|t| t.word == "as") {
            next += 1;
        }
        if self.tokens.get(next).is_some_and(|t| is_name(&t.word)) {
            next
        } else {
            ix
        }
    }

    /// Where `name [(cols)] AS [NOT] [MATERIALIZED] (…)` starting at `start`
    /// closes its body.
    fn cte_end(&self, start: usize) -> Option<usize> {
        let first = self.tokens.iter().position(|t| t.start >= start)?;
        let depth = self.tokens[first].depth;
        let as_ix = (first..self.tokens.len())
            .find(|&ix| self.tokens[ix].depth == depth && self.tokens[ix].word == "as")?;
        let open = (as_ix..self.tokens.len()).find(|&ix| self.tokens[ix].word == "(")?;
        Some(self.tokens[self.matching(open)?].end)
    }

    /// The `)` closing the `(` at token `open`.
    fn matching(&self, open: usize) -> Option<usize> {
        let depth = self.tokens[open].depth;
        (open + 1..self.tokens.len())
            .find(|&ix| self.tokens[ix].word == ")" && self.tokens[ix].depth == depth)
    }

    /// Where the clause running from token `from` ends: before a `stops`
    /// token at its own level, or before the paren that closes its level.
    /// `None` when it stops at once.
    fn clause_end(&self, from: usize, stops: &[&str]) -> Option<usize> {
        let depth = self.tokens.get(from)?.depth;
        let mut end = None;
        for token in &self.tokens[from..] {
            if token.depth < depth
                || (token.depth == depth
                    && (token.word == ")" || stops.contains(&token.word.as_str())))
            {
                break;
            }
            end = Some(token.end);
        }
        end
    }
}

/// Give a node with no span of its own its parent's, so a `Bitmap Index
/// Scan` selects what its heap scan does. Returns the index after `plan`'s
/// subtree.
fn inherit(
    plan: &Value,
    spans: &mut [Option<Range<usize>>],
    at: usize,
    parent: Option<&Range<usize>>,
) -> usize {
    if spans[at].is_none() {
        spans[at] = parent.cloned();
    }
    let own = spans[at].clone();
    let mut next = at + 1;
    for child in plan
        .get("Plans")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        next = inherit(child, spans, next, own.as_ref());
    }
    next
}

/// The statement's tokens, with paren levels.
fn tokens(sql: &str) -> Option<Vec<Token>> {
    let scanned = pgls_query::scan(sql).ok()?;
    let mut out = Vec::with_capacity(scanned.tokens.len());
    let mut open: Vec<usize> = Vec::new();
    for token in &scanned.tokens {
        let (Ok(start), Ok(end)) = (usize::try_from(token.start), usize::try_from(token.end))
        else {
            continue;
        };
        let word = sql.get(start..end)?.to_lowercase();
        // A paren sits at the level outside it, so its own `group` is the
        // enclosing one.
        if word == ")" {
            open.pop();
        }
        let (depth, group) = (open.len(), open.last().copied());
        if word == "(" {
            open.push(out.len());
        }
        out.push(Token {
            start,
            end,
            word,
            depth,
            group,
        });
    }
    Some(out)
}

/// Whether a token can be an alias: an identifier, plain or quoted, that is
/// not a clause keyword.
fn is_name(word: &str) -> bool {
    let plain = word
        .chars()
        .next()
        .is_some_and(|c| c.is_alphabetic() || c == '_' || c == '"');
    plain && !JOIN_STOPS.contains(&word) && !CLAUSE_STOPS.contains(&word) && word != "on"
}

fn union(a: &Range<usize>, b: &Range<usize>) -> Range<usize> {
    a.start.min(b.start)..a.end.max(b.end)
}

fn text<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Where each node of `plan` points in `sql`, pre-order. Parsing runs on
    /// a big stack, as the language server's worker does (`lsp::WORKER_STACK`).
    fn spans(sql: &str, plan: &str) -> Vec<Option<Range<usize>>> {
        let (sql, plan) = (sql.to_string(), plan.to_string());
        std::thread::Builder::new()
            .stack_size(64 << 20)
            .spawn(move || {
                let plan: Value = serde_json::from_str(&plan).unwrap();
                Locator::new(&sql).unwrap().locate(&plan)
            })
            .unwrap()
            .join()
            .unwrap()
    }

    /// The text each node of `plan` selects in `sql`, pre-order.
    fn sources<'a>(sql: &'a str, plan: &str) -> Vec<Option<&'a str>> {
        spans(sql, plan)
            .into_iter()
            .map(|span| span.map(|span| &sql[span]))
            .collect()
    }

    #[test]
    fn a_scan_selects_its_from_item() {
        let sql = "select * from public.orders as o where o.id = 1";
        let plan = r#"{"Node Type": "Seq Scan", "Relation Name": "orders", "Alias": "o"}"#;
        assert_eq!(sources(sql, plan), [Some("public.orders as o")]);
    }

    #[test]
    fn a_repeated_alias_is_told_apart_by_its_suffix() {
        let sql = "select * from t join t on true";
        let plan = r#"{"Node Type": "Nested Loop", "Plans": [
            {"Node Type": "Seq Scan", "Relation Name": "t", "Alias": "t_1"},
            {"Node Type": "Seq Scan", "Relation Name": "t", "Alias": "t"}]}"#;
        let found = sources(sql, plan);
        assert_eq!(found[0], Some("t join t on true"));
        let spans = spans(sql, plan);
        assert_eq!(spans[1], Some(21..22));
        assert_eq!(spans[2], Some(14..15));
    }

    #[test]
    fn a_join_runs_through_its_condition() {
        let sql =
            "select * from orders o join customers c on c.id = o.customer_id where o.total > 5";
        let plan = r#"{"Node Type": "Hash Join", "Plans": [
            {"Node Type": "Seq Scan", "Relation Name": "orders", "Alias": "o"},
            {"Node Type": "Hash", "Plans": [
                {"Node Type": "Seq Scan", "Relation Name": "customers", "Alias": "c"}]}]}"#;
        assert_eq!(
            sources(sql, plan),
            [
                Some("orders o join customers c on c.id = o.customer_id"),
                Some("orders o"),
                Some("customers c"),
                Some("customers c"),
            ]
        );
    }

    #[test]
    fn clause_nodes_select_their_clause() {
        let sql = "select status, count(*) from orders group by status order by 2 desc limit 10";
        let plan = r#"{"Node Type": "Limit", "Plans": [
            {"Node Type": "Sort", "Plans": [
                {"Node Type": "Aggregate", "Group Key": ["status"], "Plans": [
                    {"Node Type": "Seq Scan", "Relation Name": "orders", "Alias": "orders"}]}]}]}"#;
        assert_eq!(
            sources(sql, plan),
            [
                Some("limit 10"),
                Some("order by 2 desc"),
                Some("group by status"),
                Some("orders"),
            ]
        );
    }

    #[test]
    fn a_window_order_by_is_not_the_statement_s() {
        let sql = "select row_number() over (order by id) from t order by id";
        let plan = r#"{"Node Type": "Sort", "Plans": [
            {"Node Type": "Seq Scan", "Relation Name": "t", "Alias": "t"}]}"#;
        assert_eq!(sources(sql, plan)[0], Some("order by id"));
    }

    #[test]
    fn a_subplan_selects_its_sub_select() {
        let sql = "select * from a where exists (select 1 from b where b.a_id = a.id)";
        let plan = r#"{"Node Type": "Seq Scan", "Relation Name": "a", "Alias": "a", "Plans": [
            {"Node Type": "Seq Scan", "Subplan Name": "SubPlan 1",
             "Relation Name": "b", "Alias": "b"}]}"#;
        assert_eq!(
            sources(sql, plan),
            [
                Some("a"),
                Some("exists (select 1 from b where b.a_id = a.id)")
            ]
        );
    }

    #[test]
    fn a_cte_plan_selects_its_definition_and_the_scan_its_use() {
        let sql = "with recent as (select * from orders) select * from recent r";
        let plan = r#"{"Node Type": "CTE Scan", "CTE Name": "recent", "Alias": "r", "Plans": [
            {"Node Type": "Seq Scan", "Subplan Name": "CTE recent",
             "Relation Name": "orders", "Alias": "orders"}]}"#;
        assert_eq!(
            sources(sql, plan),
            [Some("recent r"), Some("recent as (select * from orders)")]
        );
    }

    #[test]
    fn a_subquery_scan_selects_the_sub_select_with_its_alias() {
        let sql = "select * from (select id from t limit 3) as s";
        let plan = r#"{"Node Type": "Subquery Scan", "Alias": "s", "Plans": [
            {"Node Type": "Limit", "Plans": [
                {"Node Type": "Seq Scan", "Relation Name": "t", "Alias": "t"}]}]}"#;
        assert_eq!(
            sources(sql, plan),
            [
                Some("(select id from t limit 3) as s"),
                Some("limit 3"),
                Some("t")
            ]
        );
    }

    #[test]
    fn a_function_scan_selects_the_call() {
        let sql = "select * from generate_series(1, 10) as g(n)";
        let plan =
            r#"{"Node Type": "Function Scan", "Function Name": "generate_series", "Alias": "g"}"#;
        assert_eq!(sources(sql, plan), [Some("generate_series(1, 10) as g")]);
    }

    #[test]
    fn a_table_from_an_inlined_view_has_no_source() {
        let sql = "select * from my_view";
        let plan = r#"{"Node Type": "Seq Scan", "Relation Name": "orders", "Alias": "orders"}"#;
        assert_eq!(sources(sql, plan), [None]);
    }
}
