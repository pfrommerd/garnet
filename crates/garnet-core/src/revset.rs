//! Revsets as values. A [`RevsetQuery`] is jj's revset syntax as an owned,
//! serializable tree: it names revisions without resolving them, so `::@`
//! costs the same to send whether it selects ten commits or a million.
//! A [`RevsetEvaluator`] resolves one against a pinned repository view.
use std::fmt::{self, Write as _};
use std::sync::Arc;

use futures::stream::LocalBoxStream;
use futures::{StreamExt as _, TryStreamExt as _};
use jj_lib::backend::CommitId;
use jj_lib::fileset::FilesetAliasesMap;
use jj_lib::id_prefix::IdPrefixContext;
use jj_lib::object_id::ObjectId as _;
use jj_lib::ref_name::WorkspaceName;
use jj_lib::repo::ReadonlyRepo;
use jj_lib::revset::{
    self, ExpressionKind, ExpressionNode, GENERATION_RANGE_FULL, PARENTS_RANGE_FULL,
    ResolvedRevset, RevsetAliasesMap, RevsetDiagnostics, RevsetExpression, RevsetExtensions,
    RevsetParseContext, RevsetWorkspaceContext, SymbolResolver,
};
use jj_lib::ui_path::RepoPathUiConverter;
use serde::{Deserialize, Serialize};

use crate::Result;

/// `~x`, `::x`, `x::`, `..x`, `x..`, `x-` and `x+`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum UnaryOp {
    Negate,
    DagRangePre,
    DagRangePost,
    RangePre,
    RangePost,
    Parents,
    Children,
}

/// `x & y`, `x ~ y`, `x::y` and `x..y`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum BinaryOp {
    Intersection,
    Difference,
    DagRange,
    Range,
}

/// An unresolved revset expression over commits named by `C`.
///
/// The variants are those of jj's parser, one for one, so every jj revset has
/// a tree and every tree renders back to jj syntax. Functions and aliases are
/// kept by name: what `mine()` or `trunk()` selects is decided where the query
/// is evaluated. A hex-looking token is a symbol like any other; [`Self::Commit`]
/// is for callers that already hold an exact id.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum RevsetQuery<C> {
    /// Exactly this commit, visible or not.
    Commit(C),
    /// An unquoted symbol: a bookmark, tag, or id prefix.
    Identifier(String),
    /// A quoted symbol or string.
    String(String),
    /// `kind:value`, as in `glob:"v*"`.
    Pattern {
        kind: String,
        value: Box<Self>,
    },
    /// `name@remote`.
    RemoteSymbol {
        name: String,
        remote: String,
    },
    /// `name@`: the working-copy commit of a named working copy.
    AtWorkspace(String),
    /// `@`: the working-copy commit of the workspace searched.
    AtCurrentWorkspace,
    /// `::` on its own.
    DagRangeAll,
    /// `..` on its own.
    RangeAll,
    Unary(UnaryOp, Box<Self>),
    Binary(BinaryOp, Box<Self>, Box<Self>),
    /// `x | y | ..`.
    UnionAll(Vec<Self>),
    /// `name(args.., key=value..)`: a built-in function or an alias.
    FunctionCall {
        name: String,
        args: Vec<Self>,
        keyword_args: Vec<(String, Self)>,
    },
}

/// `::@`: the working-copy commit and its history.
impl<C> Default for RevsetQuery<C> {
    fn default() -> Self {
        Self::AtCurrentWorkspace.ancestors()
    }
}

impl<C> RevsetQuery<C> {
    /// Parse jj revset syntax. Names are not resolved and aliases not expanded.
    pub fn parse(text: &str) -> Result<Self> {
        let node = revset::parse_program(text).map_err(|e| e.to_string())?;
        Ok(Self::from_node(node))
    }

    fn from_node(node: ExpressionNode<'_>) -> Self {
        let boxed = |node: ExpressionNode<'_>| Box::new(Self::from_node(node));
        match node.kind {
            ExpressionKind::Identifier(name) => Self::Identifier(name.to_owned()),
            ExpressionKind::String(value) => Self::String(value),
            ExpressionKind::Pattern(pattern) => Self::Pattern {
                kind: pattern.name.to_owned(),
                value: boxed(pattern.value),
            },
            ExpressionKind::RemoteSymbol(symbol) => Self::RemoteSymbol {
                name: symbol.name.as_str().to_owned(),
                remote: symbol.remote.as_str().to_owned(),
            },
            ExpressionKind::AtWorkspace(name) => Self::AtWorkspace(name),
            ExpressionKind::AtCurrentWorkspace => Self::AtCurrentWorkspace,
            ExpressionKind::DagRangeAll => Self::DagRangeAll,
            ExpressionKind::RangeAll => Self::RangeAll,
            ExpressionKind::Unary(op, arg) => {
                let op = match op {
                    revset::UnaryOp::Negate => UnaryOp::Negate,
                    revset::UnaryOp::DagRangePre => UnaryOp::DagRangePre,
                    revset::UnaryOp::DagRangePost => UnaryOp::DagRangePost,
                    revset::UnaryOp::RangePre => UnaryOp::RangePre,
                    revset::UnaryOp::RangePost => UnaryOp::RangePost,
                    revset::UnaryOp::Parents => UnaryOp::Parents,
                    revset::UnaryOp::Children => UnaryOp::Children,
                };
                Self::Unary(op, boxed(*arg))
            }
            ExpressionKind::Binary(op, lhs, rhs) => {
                let op = match op {
                    revset::BinaryOp::Intersection => BinaryOp::Intersection,
                    revset::BinaryOp::Difference => BinaryOp::Difference,
                    revset::BinaryOp::DagRange => BinaryOp::DagRange,
                    revset::BinaryOp::Range => BinaryOp::Range,
                };
                Self::Binary(op, boxed(*lhs), boxed(*rhs))
            }
            ExpressionKind::UnionAll(nodes) => {
                Self::UnionAll(nodes.into_iter().map(Self::from_node).collect())
            }
            ExpressionKind::FunctionCall(call) => Self::FunctionCall {
                name: call.name.to_owned(),
                args: call.args.into_iter().map(Self::from_node).collect(),
                keyword_args: call
                    .keyword_args
                    .into_iter()
                    .map(|arg| (arg.name.to_owned(), Self::from_node(arg.value)))
                    .collect(),
            },
            // Only alias expansion produces these, and parsing alone expands nothing.
            ExpressionKind::AliasExpanded(_, inner) => Self::from_node(*inner),
        }
    }

    /// `name()`.
    pub fn function(name: &str, args: Vec<Self>) -> Self {
        Self::FunctionCall {
            name: name.to_owned(),
            args,
            keyword_args: vec![],
        }
    }
    /// `all()`: every visible revision.
    pub fn all() -> Self {
        Self::function("all", vec![])
    }
    /// `::self`.
    pub fn ancestors(self) -> Self {
        Self::Unary(UnaryOp::DagRangePre, Box::new(self))
    }
    /// `self::`.
    pub fn descendants(self) -> Self {
        Self::Unary(UnaryOp::DagRangePost, Box::new(self))
    }
    /// `self-`.
    pub fn parents(self) -> Self {
        Self::Unary(UnaryOp::Parents, Box::new(self))
    }
    /// `~self`.
    pub fn negated(self) -> Self {
        Self::Unary(UnaryOp::Negate, Box::new(self))
    }
    /// `self..heads`: ancestors of `heads` that are not ancestors of `self`.
    pub fn range(self, heads: Self) -> Self {
        Self::Binary(BinaryOp::Range, Box::new(self), Box::new(heads))
    }
    /// `self & other`.
    pub fn intersection(self, other: Self) -> Self {
        Self::Binary(BinaryOp::Intersection, Box::new(self), Box::new(other))
    }
    /// `self ~ other`.
    pub fn minus(self, other: Self) -> Self {
        Self::Binary(BinaryOp::Difference, Box::new(self), Box::new(other))
    }
    /// `self | other`.
    pub fn union(self, other: Self) -> Self {
        match self {
            Self::UnionAll(mut all) => {
                all.push(other);
                Self::UnionAll(all)
            }
            first => Self::UnionAll(vec![first, other]),
        }
    }

    /// The same expression over another id type.
    pub fn try_map_commit<D, E>(
        self,
        f: &mut impl FnMut(C) -> std::result::Result<D, E>,
    ) -> std::result::Result<RevsetQuery<D>, E> {
        let boxed = |q: Box<Self>, f: &mut _| q.try_map_commit(f).map(Box::new);
        Ok(match self {
            Self::Commit(c) => RevsetQuery::Commit(f(c)?),
            Self::Identifier(s) => RevsetQuery::Identifier(s),
            Self::String(s) => RevsetQuery::String(s),
            Self::Pattern { kind, value } => RevsetQuery::Pattern {
                kind,
                value: boxed(value, f)?,
            },
            Self::RemoteSymbol { name, remote } => RevsetQuery::RemoteSymbol { name, remote },
            Self::AtWorkspace(name) => RevsetQuery::AtWorkspace(name),
            Self::AtCurrentWorkspace => RevsetQuery::AtCurrentWorkspace,
            Self::DagRangeAll => RevsetQuery::DagRangeAll,
            Self::RangeAll => RevsetQuery::RangeAll,
            Self::Unary(op, arg) => RevsetQuery::Unary(op, boxed(arg, f)?),
            Self::Binary(op, lhs, rhs) => RevsetQuery::Binary(op, boxed(lhs, f)?, boxed(rhs, f)?),
            Self::UnionAll(all) => RevsetQuery::UnionAll(
                all.into_iter()
                    .map(|q| q.try_map_commit(f))
                    .collect::<std::result::Result<_, E>>()?,
            ),
            Self::FunctionCall {
                name,
                args,
                keyword_args,
            } => RevsetQuery::FunctionCall {
                name,
                args: args
                    .into_iter()
                    .map(|q| q.try_map_commit(f))
                    .collect::<std::result::Result<_, E>>()?,
                keyword_args: keyword_args
                    .into_iter()
                    .map(|(k, q)| Ok((k, q.try_map_commit(f)?)))
                    .collect::<std::result::Result<_, E>>()?,
            },
        })
    }

    /// jj syntax for this expression, with `hex` rendering exact commit ids.
    /// Parsing the result gives back an equivalent tree.
    pub fn render(&self, hex: &dyn Fn(&C) -> String) -> Result<String> {
        let mut out = String::new();
        self.write(&mut out, hex, UNION)?;
        Ok(out)
    }

    /// How loosely the outermost operator binds; an operand is parenthesized
    /// when it binds more loosely than its position allows.
    fn level(&self) -> u8 {
        match self {
            Self::Unary(UnaryOp::Parents | UnaryOp::Children, _) => POSTFIX,
            // A pattern's value extends over any `-` and `+` that follow it.
            Self::Pattern { .. } => PATTERN,
            Self::DagRangeAll | Self::RangeAll => RANGE,
            Self::Unary(UnaryOp::Negate, _) => NEGATE,
            Self::Unary(..) => RANGE,
            Self::Binary(BinaryOp::DagRange | BinaryOp::Range, ..) => RANGE,
            Self::Binary(..) => INFIX,
            Self::UnionAll(_) => UNION,
            _ => 0,
        }
    }

    fn write(&self, out: &mut String, hex: &dyn Fn(&C) -> String, allowed: u8) -> Result<()> {
        if self.level() > allowed {
            out.push('(');
            self.write(out, hex, UNION)?;
            out.push(')');
            return Ok(());
        }
        match self {
            Self::Commit(id) => {
                let hex = hex(id);
                if hex.is_empty() || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return Err("commit id does not render as hex".into());
                }
                write!(out, "commit_id(\"{hex}\")")?;
            }
            // A name the grammar would read differently is still that name.
            Self::Identifier(name) if is_identifier(name) => out.push_str(name),
            Self::Identifier(name) | Self::String(name) => quote(out, name),
            Self::Pattern { kind, value } => {
                out.push_str(strict_identifier(kind)?);
                out.push(':');
                value.write(out, hex, POSTFIX)?;
            }
            Self::RemoteSymbol { name, remote } => {
                out.push_str(&revset::format_remote_symbol(name, remote));
            }
            Self::AtWorkspace(name) => {
                out.push_str(&revset::format_symbol(name));
                out.push('@');
            }
            Self::AtCurrentWorkspace => out.push('@'),
            Self::DagRangeAll => out.push_str("::"),
            Self::RangeAll => out.push_str(".."),
            Self::Unary(op, arg) => {
                let (prefix, suffix, operand) = match op {
                    UnaryOp::Negate => ("~", "", NEGATE),
                    UnaryOp::DagRangePre => ("::", "", PATTERN),
                    UnaryOp::DagRangePost => ("", "::", PATTERN),
                    UnaryOp::RangePre => ("..", "", PATTERN),
                    UnaryOp::RangePost => ("", "..", PATTERN),
                    UnaryOp::Parents => ("", "-", POSTFIX),
                    UnaryOp::Children => ("", "+", POSTFIX),
                };
                out.push_str(prefix);
                arg.write(out, hex, operand)?;
                out.push_str(suffix);
            }
            Self::Binary(op, lhs, rhs) => {
                // Ranges do not chain; `&` and `~` associate to the left.
                let (text, left, right) = match op {
                    BinaryOp::DagRange => ("::", PATTERN, PATTERN),
                    BinaryOp::Range => ("..", PATTERN, PATTERN),
                    BinaryOp::Intersection => (" & ", INFIX, NEGATE),
                    BinaryOp::Difference => (" ~ ", INFIX, NEGATE),
                };
                lhs.write(out, hex, left)?;
                out.push_str(text);
                rhs.write(out, hex, right)?;
            }
            Self::UnionAll(all) => match all.as_slice() {
                [] => out.push_str("none()"),
                all => {
                    for (i, item) in all.iter().enumerate() {
                        if i > 0 {
                            out.push_str(" | ");
                        }
                        item.write(out, hex, INFIX)?;
                    }
                }
            },
            Self::FunctionCall {
                name,
                args,
                keyword_args,
            } => {
                let mut bytes = name.bytes();
                if !bytes
                    .next()
                    .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
                    || !bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
                {
                    return Err(format!("invalid revset function name: {name:?}").into());
                }
                out.push_str(name);
                out.push('(');
                let mut first = true;
                let mut separate = |out: &mut String| {
                    if !std::mem::take(&mut first) {
                        out.push_str(", ");
                    }
                };
                for arg in args {
                    separate(out);
                    arg.write(out, hex, UNION)?;
                }
                for (key, value) in keyword_args {
                    separate(out);
                    out.push_str(strict_identifier(key)?);
                    out.push('=');
                    value.write(out, hex, UNION)?;
                }
                out.push(')');
            }
        }
        Ok(())
    }
}

const POSTFIX: u8 = 1;
const PATTERN: u8 = 2;
const RANGE: u8 = 3;
const NEGATE: u8 = 4;
const INFIX: u8 = 5;
const UNION: u8 = 6;

fn is_identifier(name: &str) -> bool {
    matches!(
        revset::parse_program(name).map(|node| node.kind),
        Ok(ExpressionKind::Identifier(parsed)) if parsed == name
    )
}

/// Pattern kinds and parameter names: ASCII words joined by `.`, `-` or `+`.
fn strict_identifier(name: &str) -> Result<&str> {
    let word = |part: &str| {
        !part.is_empty()
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'/')
    };
    if name.split(['.', '-', '+']).all(word) {
        Ok(name)
    } else {
        Err(format!("invalid revset name: {name:?}").into())
    }
}

fn quote(out: &mut String, text: &str) {
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\r"),
            '\n' => out.push_str("\\n"),
            '\0' => out.push_str("\\0"),
            c => out.push(c),
        }
    }
    out.push('"');
}

impl fmt::Display for RevsetQuery<CommitId> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.render(&|id| id.hex()) {
            Ok(text) => f.write_str(&text),
            // Only a tree no parser produced fails to render.
            Err(_) => f.write_str("<invalid revset>"),
        }
    }
}

/// What a selection is known to be without enumerating it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shape<'a, C> {
    /// Exactly these commits.
    Commits(&'a [C]),
    /// These commits and all their ancestors.
    Ancestors(&'a [C]),
    Other,
}

/// The commits a revset selects in one repository view.
pub trait RevsetSelection {
    type CommitId;

    /// Identifies the selected set: two selections with one key hold the same commits.
    fn key(&self) -> &str;
    fn shape(&self) -> Shape<'_, Self::CommitId>;
    /// Each selected commit once, children before parents. Nothing is
    /// enumerated beyond what is consumed.
    fn commits(&self) -> LocalBoxStream<'_, Result<Self::CommitId>>;
}

/// Resolves revsets against one pinned repository view. A selection borrows
/// the view rather than copying the commits out of it.
pub trait RevsetEvaluator {
    type CommitId;
    type Selection<'repo>: RevsetSelection<CommitId = Self::CommitId>
    where
        Self: 'repo;

    fn evaluate<'repo>(
        &'repo self,
        query: &RevsetQuery<Self::CommitId>,
    ) -> Result<Self::Selection<'repo>>;
}

/// jj's own evaluation at one operation, as `jj log -r` would resolve the
/// query there: `@` is the workspace's working-copy commit, aliases come from
/// the repository settings, and file patterns are relative to the root.
pub struct JjRevsets {
    repo: Arc<ReadonlyRepo>,
    aliases: RevsetAliasesMap,
    fileset_aliases: FilesetAliasesMap,
    extensions: Arc<RevsetExtensions>,
    paths: RepoPathUiConverter,
}

impl JjRevsets {
    pub fn new(repo: Arc<ReadonlyRepo>) -> Self {
        let config = repo.settings().config();
        let mut aliases = RevsetAliasesMap::new();
        let mut fileset_aliases = FilesetAliasesMap::new();
        // Later layers override earlier ones. A declaration jj would reject
        // is not an alias, and using it reports an unknown name.
        for layer in config.layers() {
            let entries = |table: &'static str| {
                let table = layer.look_up_table(table).ok().flatten();
                table.into_iter().flat_map(|table| {
                    table.iter().filter_map(|(declaration, item)| {
                        let definition = match item.as_table_like() {
                            Some(table) => table.get("definition")?.as_str()?,
                            None => item.as_str()?,
                        };
                        Some((declaration.to_owned(), definition.to_owned()))
                    })
                })
            };
            for (declaration, definition) in entries("revset-aliases") {
                let _ = aliases.insert(declaration, definition, None);
            }
            for (declaration, definition) in entries("fileset-aliases") {
                let _ = fileset_aliases.insert(declaration, definition, None);
            }
        }
        let root = std::path::PathBuf::from("/");
        Self {
            repo,
            aliases,
            fileset_aliases,
            extensions: Arc::new(RevsetExtensions::default()),
            paths: RepoPathUiConverter::Fs {
                cwd: root.clone(),
                base: root,
            },
        }
    }

    fn resolve(&self, text: &str) -> Result<ResolvedRevset<'_>> {
        let now = jiff::Zoned::now();
        let now = (now.with().second(0).subsec_nanosecond(0).build()).unwrap_or(now);
        let context = RevsetParseContext {
            aliases_map: &self.aliases,
            local_variables: Default::default(),
            user_email: self.repo.settings().user_email(),
            // Batches of one search must resolve relative dates alike, so the clock
            // only moves by the minute.
            current_time: now,
            default_ignored_remote: None,
            fileset_aliases_map: &self.fileset_aliases,
            extensions: &self.extensions,
            workspace: Some(RevsetWorkspaceContext {
                path_converter: &self.paths,
                workspace_name: WorkspaceName::DEFAULT,
            }),
        };
        let expression =
            revset::parse(&mut RevsetDiagnostics::new(), text, &context).map_err(|e| chain(&e))?;
        let prefixes = IdPrefixContext::new(self.extensions.clone());
        let symbols = SymbolResolver::new(self.repo.as_ref(), self.extensions.symbol_resolvers())
            .with_id_prefix_context(&prefixes);
        Ok(expression
            .resolve_user_expression(self.repo.as_ref(), &symbols)
            .map_err(|e| chain(&e))?)
    }
}

/// jj reports the cause of a revset error in the source chain.
fn chain(error: &dyn std::error::Error) -> String {
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        let _ = write!(text, ": {cause}");
        source = cause.source();
    }
    text
}

impl RevsetEvaluator for JjRevsets {
    type CommitId = CommitId;
    type Selection<'repo> = JjSelection<'repo>;

    fn evaluate<'repo>(&'repo self, query: &RevsetQuery<CommitId>) -> Result<JjSelection<'repo>> {
        let text = query.render(&|id| id.hex())?;
        let (expression, other_views) = self.resolve(&text)?.into_inner();
        let list = |ids: &[CommitId]| {
            let mut ids = ids.to_vec();
            ids.sort_unstable();
            ids.dedup();
            ids
        };
        let (ancestors, commits) = match expression.as_ref() {
            // at_operation() may name commits this view's index does not hold.
            _ if !other_views.is_empty() => (false, None),
            RevsetExpression::Commits(ids) => (false, Some(list(ids))),
            RevsetExpression::Ancestors {
                heads,
                generation,
                parents_range,
            } if *generation == GENERATION_RANGE_FULL && *parents_range == PARENTS_RANGE_FULL => {
                match heads.as_ref() {
                    RevsetExpression::Commits(ids) => (true, Some(list(ids))),
                    _ => (false, None),
                }
            }
            _ => (false, None),
        };
        let hexes = |ids: &[CommitId]| ids.iter().map(|id| id.hex()).collect::<Vec<_>>().join(",");
        let key = match &commits {
            Some(ids) if ancestors => format!("ancestors:{}", hexes(ids)),
            Some(ids) => format!("commits:{}", hexes(ids)),
            // What `all()` and hidden commits mean depends on the visible heads.
            None => {
                let mut heads: Vec<_> = self.repo.view().heads().iter().cloned().collect();
                heads.sort_unstable();
                // Another operation is named relative to this one.
                let operation = match other_views.is_empty() {
                    true => String::new(),
                    false => format!(" from {}", self.repo.op_id().hex()),
                };
                format!("{expression:?} at {}{operation}", hexes(&heads))
            }
        };
        Ok(JjSelection {
            resolved: self.resolve(&text)?,
            key,
            ancestors,
            commits,
        })
    }
}

pub struct JjSelection<'repo> {
    resolved: ResolvedRevset<'repo>,
    key: String,
    ancestors: bool,
    commits: Option<Vec<CommitId>>,
}

impl RevsetSelection for JjSelection<'_> {
    type CommitId = CommitId;

    fn key(&self) -> &str {
        &self.key
    }
    fn shape(&self) -> Shape<'_, CommitId> {
        match &self.commits {
            Some(ids) if self.ancestors => Shape::Ancestors(ids),
            Some(ids) => Shape::Commits(ids),
            None => Shape::Other,
        }
    }
    fn commits(&self) -> LocalBoxStream<'_, Result<CommitId>> {
        match self.resolved.evaluate() {
            Ok(revset) => revset.stream().map_err(|e| chain(&e).into()).boxed_local(),
            Err(e) => futures::stream::once(async move { Err(chain(&e).into()) }).boxed_local(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trip(text: &str) -> String {
        let query = RevsetQuery::<CommitId>::parse(text).unwrap();
        let rendered = query.to_string();
        assert_eq!(
            RevsetQuery::<CommitId>::parse(&rendered).unwrap(),
            query,
            "{text} rendered as {rendered}"
        );
        rendered
    }

    #[test]
    fn jj_syntax_survives_the_tree() {
        for text in [
            "@",
            "::@",
            "@--",
            "main..@",
            "main::@",
            "::",
            "..",
            "~::",
            "x-::",
            "(x::y)-",
            "(::x)::",
            "(a..b)..c",
            "a & (b | c)",
            "a ~ (b ~ c)",
            "a ~ b ~ c",
            "~(a & b)",
            "~a & ~~b",
            "(a | b)-",
            "main@origin",
            "other@",
            "\"quoted name\"@\"a remote\"",
            "\"tab\\tquote\\\"slash\\\\\"",
            "'raw \\ string'",
            "v1.2-rc+3",
            "glob:\"v*\"",
            "(glob:x)-",
            "glob:x-",
            "remote_bookmarks(remote=glob:\"up*\")",
            "ancestors(heads(all()), 3)",
            "files(src/lib.rs) & author(exact:\"A B\")",
            "description(regex:'^fix') | mine()",
            "at_operation(@-, bookmarks())",
            "coalesce(present(trunk()), root())",
            "author_date(after:\"2 weeks ago\")",
        ] {
            round_trip(text);
        }
        assert_eq!(round_trip("( main )..( @ )"), "main..@");
        assert_eq!(round_trip("a|b|c"), "a | b | c");
    }

    #[test]
    fn built_expressions_render_as_jj_writes_them() {
        type Q = RevsetQuery<CommitId>;
        let id = CommitId::from_bytes(&[0xab; 4]);
        assert_eq!(Q::default().to_string(), "::@");
        assert_eq!(
            Q::Commit(id.clone()).ancestors().to_string(),
            "::commit_id(\"abababab\")"
        );
        let main = || Q::Identifier("main".into());
        assert_eq!(
            main()
                .range(Q::AtCurrentWorkspace)
                .union(Q::all())
                .to_string(),
            "main..@ | all()"
        );
        assert_eq!(
            main().union(Q::RangeAll).parents().to_string(),
            "(main | ..)-"
        );
        // Not an identifier to the grammar, so it must not be written bare.
        assert_eq!(Q::Identifier("a b".into()).to_string(), "\"a b\"");
        assert_eq!(Q::Identifier("x-".into()).parents().to_string(), "\"x-\"-");
        assert!(
            Q::function("all() | x", vec![])
                .render(&|id| id.hex())
                .is_err()
        );
        assert_eq!(
            Q::Commit(id)
                .try_map_commit(&mut |id: CommitId| Ok::<_, ()>(id.hex()))
                .unwrap(),
            RevsetQuery::Commit("abababab".to_owned())
        );
    }
}
