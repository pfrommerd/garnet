//! jj's resolved revset expressions as they cross the socket. The client
//! resolves symbols against its own view; the index that evaluates the result
//! lives with the server.
use std::ops::Range;

use jj_lib::backend::MillisSinceEpoch;
use jj_lib::fileset::{FilePattern, FilesetExpression};
use jj_lib::matchers::PathGlobPattern;
use jj_lib::revset::{
    DiffMatchSide, ResolvedExpression, ResolvedPredicateExpression, RevsetFilterPredicate,
};
use jj_lib::str_util::{StringExpression, StringPattern};
use jj_lib::time_util::DatePattern;
use serde::{Deserialize, Serialize};

use super::{ApiError, ApiResult, Id, path_from_wire, path_to_wire};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum WireExpression {
    Commits(Vec<Id>),
    Ancestors {
        heads: Box<Self>,
        generation: Range<u64>,
        parents_range: Range<u32>,
    },
    Range {
        roots: Box<Self>,
        heads: Box<Self>,
        generation: Range<u64>,
        parents_range: Range<u32>,
    },
    DagRange {
        roots: Box<Self>,
        heads: Box<Self>,
        generation_from_roots: Range<u64>,
    },
    Reachable {
        sources: Box<Self>,
        domain: Box<Self>,
    },
    Heads(Box<Self>),
    HeadsRange {
        roots: Box<Self>,
        heads: Box<Self>,
        parents_range: Range<u32>,
        filter: Option<WirePredicate>,
    },
    Roots(Box<Self>),
    Forks {
        heads: Box<Self>,
    },
    ForkPoint(Box<Self>),
    MergePoint {
        roots: Box<Self>,
        visible_heads: Box<Self>,
    },
    Bisect(Box<Self>),
    HasSize {
        candidates: Box<Self>,
        count: usize,
    },
    Latest {
        candidates: Box<Self>,
        count: usize,
    },
    Coalesce(Box<Self>, Box<Self>),
    Union(Box<Self>, Box<Self>),
    FilterWithin {
        candidates: Box<Self>,
        predicate: WirePredicate,
    },
    Intersection(Box<Self>, Box<Self>),
    Difference(Box<Self>, Box<Self>),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum WirePredicate {
    Filter(WireFilter),
    Divergent { visible_heads: Vec<Id> },
    Set(Box<WireExpression>),
    NotIn(Box<Self>),
    Union(Box<Self>, Box<Self>),
    Intersection(Box<Self>, Box<Self>),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum WireFilter {
    ParentCount(Range<u32>),
    Description(WireStrings),
    Subject(WireStrings),
    AuthorName(WireStrings),
    AuthorEmail(WireStrings),
    AuthorDate(WireDate),
    CommitterName(WireStrings),
    CommitterEmail(WireStrings),
    CommitterDate(WireDate),
    File(WireFileset),
    DiffLines {
        text: WireStrings,
        files: WireFileset,
        side: WireSide,
    },
    HasConflict,
    Signed,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub enum WireSide {
    Either,
    Left,
    Right,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub enum WireDate {
    AtOrAfter(i64),
    Before(i64),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum WireStrings {
    /// A pattern by the kind jj's syntax names it, as in `glob-i`.
    Pattern {
        kind: String,
        value: String,
    },
    NotIn(Box<Self>),
    Union(Box<Self>, Box<Self>),
    Intersection(Box<Self>, Box<Self>),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum WireFileset {
    None,
    All,
    FilePath(String),
    PrefixPath(String),
    FileGlob {
        dir: String,
        pattern: String,
        ignore_case: bool,
    },
    PrefixGlob {
        dir: String,
        pattern: String,
        ignore_case: bool,
    },
    UnionAll(Vec<Self>),
    Intersection(Box<Self>, Box<Self>),
    Difference(Box<Self>, Box<Self>),
}

fn ids(ids: &[jj_lib::backend::CommitId]) -> Vec<Id> {
    ids.iter().map(Id::of).collect()
}
fn commits(ids: &[Id]) -> Vec<jj_lib::backend::CommitId> {
    ids.iter().map(Id::commit).collect()
}

impl TryFrom<&ResolvedExpression> for WireExpression {
    type Error = ApiError;

    fn try_from(expression: &ResolvedExpression) -> ApiResult<Self> {
        use ResolvedExpression as E;
        let b = |e: &E| Self::try_from(e).map(Box::new);
        Ok(match expression {
            E::Commits(commits) => Self::Commits(ids(commits)),
            E::Ancestors {
                heads,
                generation,
                parents_range,
            } => Self::Ancestors {
                heads: b(heads)?,
                generation: generation.clone(),
                parents_range: parents_range.clone(),
            },
            E::Range {
                roots,
                heads,
                generation,
                parents_range,
            } => Self::Range {
                roots: b(roots)?,
                heads: b(heads)?,
                generation: generation.clone(),
                parents_range: parents_range.clone(),
            },
            E::DagRange {
                roots,
                heads,
                generation_from_roots,
            } => Self::DagRange {
                roots: b(roots)?,
                heads: b(heads)?,
                generation_from_roots: generation_from_roots.clone(),
            },
            E::Reachable { sources, domain } => Self::Reachable {
                sources: b(sources)?,
                domain: b(domain)?,
            },
            E::Heads(inner) => Self::Heads(b(inner)?),
            E::HeadsRange {
                roots,
                heads,
                parents_range,
                filter,
            } => Self::HeadsRange {
                roots: b(roots)?,
                heads: b(heads)?,
                parents_range: parents_range.clone(),
                filter: filter.as_ref().map(WirePredicate::try_from).transpose()?,
            },
            E::Roots(inner) => Self::Roots(b(inner)?),
            E::Forks { heads } => Self::Forks { heads: b(heads)? },
            E::ForkPoint(inner) => Self::ForkPoint(b(inner)?),
            E::MergePoint {
                roots,
                visible_heads,
            } => Self::MergePoint {
                roots: b(roots)?,
                visible_heads: b(visible_heads)?,
            },
            E::Bisect(inner) => Self::Bisect(b(inner)?),
            E::HasSize { candidates, count } => Self::HasSize {
                candidates: b(candidates)?,
                count: *count,
            },
            E::Latest { candidates, count } => Self::Latest {
                candidates: b(candidates)?,
                count: *count,
            },
            E::Coalesce(x, y) => Self::Coalesce(b(x)?, b(y)?),
            E::Union(x, y) => Self::Union(b(x)?, b(y)?),
            E::FilterWithin {
                candidates,
                predicate,
            } => Self::FilterWithin {
                candidates: b(candidates)?,
                predicate: predicate.try_into()?,
            },
            E::Intersection(x, y) => Self::Intersection(b(x)?, b(y)?),
            E::Difference(x, y) => Self::Difference(b(x)?, b(y)?),
        })
    }
}

impl TryFrom<WireExpression> for ResolvedExpression {
    type Error = ApiError;

    fn try_from(expression: WireExpression) -> ApiResult<Self> {
        use WireExpression as W;
        let b = |e: Box<W>| Self::try_from(*e).map(Box::new);
        Ok(match expression {
            W::Commits(ids) => Self::Commits(commits(&ids)),
            W::Ancestors {
                heads,
                generation,
                parents_range,
            } => Self::Ancestors {
                heads: b(heads)?,
                generation,
                parents_range,
            },
            W::Range {
                roots,
                heads,
                generation,
                parents_range,
            } => Self::Range {
                roots: b(roots)?,
                heads: b(heads)?,
                generation,
                parents_range,
            },
            W::DagRange {
                roots,
                heads,
                generation_from_roots,
            } => Self::DagRange {
                roots: b(roots)?,
                heads: b(heads)?,
                generation_from_roots,
            },
            W::Reachable { sources, domain } => Self::Reachable {
                sources: b(sources)?,
                domain: b(domain)?,
            },
            W::Heads(inner) => Self::Heads(b(inner)?),
            W::HeadsRange {
                roots,
                heads,
                parents_range,
                filter,
            } => Self::HeadsRange {
                roots: b(roots)?,
                heads: b(heads)?,
                parents_range,
                filter: filter.map(TryInto::try_into).transpose()?,
            },
            W::Roots(inner) => Self::Roots(b(inner)?),
            W::Forks { heads } => Self::Forks { heads: b(heads)? },
            W::ForkPoint(inner) => Self::ForkPoint(b(inner)?),
            W::MergePoint {
                roots,
                visible_heads,
            } => Self::MergePoint {
                roots: b(roots)?,
                visible_heads: b(visible_heads)?,
            },
            W::Bisect(inner) => Self::Bisect(b(inner)?),
            W::HasSize { candidates, count } => Self::HasSize {
                candidates: b(candidates)?,
                count,
            },
            W::Latest { candidates, count } => Self::Latest {
                candidates: b(candidates)?,
                count,
            },
            W::Coalesce(x, y) => Self::Coalesce(b(x)?, b(y)?),
            W::Union(x, y) => Self::Union(b(x)?, b(y)?),
            W::FilterWithin {
                candidates,
                predicate,
            } => Self::FilterWithin {
                candidates: b(candidates)?,
                predicate: predicate.try_into()?,
            },
            W::Intersection(x, y) => Self::Intersection(b(x)?, b(y)?),
            W::Difference(x, y) => Self::Difference(b(x)?, b(y)?),
        })
    }
}

impl TryFrom<&ResolvedPredicateExpression> for WirePredicate {
    type Error = ApiError;

    fn try_from(predicate: &ResolvedPredicateExpression) -> ApiResult<Self> {
        use ResolvedPredicateExpression as P;
        let b = |p: &P| Self::try_from(p).map(Box::new);
        Ok(match predicate {
            P::Filter(filter) => Self::Filter(filter.try_into()?),
            P::Divergent { visible_heads } => Self::Divergent {
                visible_heads: ids(visible_heads),
            },
            P::Set(set) => Self::Set(Box::new(set.as_ref().try_into()?)),
            P::NotIn(inner) => Self::NotIn(b(inner)?),
            P::Union(x, y) => Self::Union(b(x)?, b(y)?),
            P::Intersection(x, y) => Self::Intersection(b(x)?, b(y)?),
        })
    }
}

impl TryFrom<WirePredicate> for ResolvedPredicateExpression {
    type Error = ApiError;

    fn try_from(predicate: WirePredicate) -> ApiResult<Self> {
        use WirePredicate as W;
        let b = |p: Box<W>| Self::try_from(*p).map(Box::new);
        Ok(match predicate {
            W::Filter(filter) => Self::Filter(filter.try_into()?),
            W::Divergent { visible_heads } => Self::Divergent {
                visible_heads: commits(&visible_heads),
            },
            W::Set(set) => Self::Set(Box::new((*set).try_into()?)),
            W::NotIn(inner) => Self::NotIn(b(inner)?),
            W::Union(x, y) => Self::Union(b(x)?, b(y)?),
            W::Intersection(x, y) => Self::Intersection(b(x)?, b(y)?),
        })
    }
}

impl TryFrom<&RevsetFilterPredicate> for WireFilter {
    type Error = ApiError;

    fn try_from(filter: &RevsetFilterPredicate) -> ApiResult<Self> {
        use RevsetFilterPredicate as F;
        Ok(match filter {
            F::ParentCount(range) => Self::ParentCount(range.clone()),
            F::Description(s) => Self::Description(s.into()),
            F::Subject(s) => Self::Subject(s.into()),
            F::AuthorName(s) => Self::AuthorName(s.into()),
            F::AuthorEmail(s) => Self::AuthorEmail(s.into()),
            F::AuthorDate(date) => Self::AuthorDate(date.into()),
            F::CommitterName(s) => Self::CommitterName(s.into()),
            F::CommitterEmail(s) => Self::CommitterEmail(s.into()),
            F::CommitterDate(date) => Self::CommitterDate(date.into()),
            F::File(files) => Self::File(files.into()),
            F::DiffLines { text, files, side } => Self::DiffLines {
                text: text.into(),
                files: files.into(),
                side: match side {
                    DiffMatchSide::Either => WireSide::Either,
                    DiffMatchSide::Left => WireSide::Left,
                    DiffMatchSide::Right => WireSide::Right,
                },
            },
            F::HasConflict => Self::HasConflict,
            F::Signed => Self::Signed,
            // An extension is code of the client's process.
            F::Extension(extension) => {
                return Err(ApiError::Unsupported(format!(
                    "The revset filter {extension:?} cannot be evaluated through a mount"
                )));
            }
        })
    }
}

impl TryFrom<WireFilter> for RevsetFilterPredicate {
    type Error = ApiError;

    fn try_from(filter: WireFilter) -> ApiResult<Self> {
        use WireFilter as W;
        Ok(match filter {
            W::ParentCount(range) => Self::ParentCount(range),
            W::Description(s) => Self::Description(s.try_into()?),
            W::Subject(s) => Self::Subject(s.try_into()?),
            W::AuthorName(s) => Self::AuthorName(s.try_into()?),
            W::AuthorEmail(s) => Self::AuthorEmail(s.try_into()?),
            W::AuthorDate(date) => Self::AuthorDate(date.into()),
            W::CommitterName(s) => Self::CommitterName(s.try_into()?),
            W::CommitterEmail(s) => Self::CommitterEmail(s.try_into()?),
            W::CommitterDate(date) => Self::CommitterDate(date.into()),
            W::File(files) => Self::File(files.try_into()?),
            W::DiffLines { text, files, side } => Self::DiffLines {
                text: text.try_into()?,
                files: files.try_into()?,
                side: match side {
                    WireSide::Either => DiffMatchSide::Either,
                    WireSide::Left => DiffMatchSide::Left,
                    WireSide::Right => DiffMatchSide::Right,
                },
            },
            W::HasConflict => Self::HasConflict,
            W::Signed => Self::Signed,
        })
    }
}

impl From<&DatePattern> for WireDate {
    fn from(date: &DatePattern) -> Self {
        match date {
            DatePattern::AtOrAfter(at) => Self::AtOrAfter(at.0),
            DatePattern::Before(at) => Self::Before(at.0),
        }
    }
}
impl From<WireDate> for DatePattern {
    fn from(date: WireDate) -> Self {
        match date {
            WireDate::AtOrAfter(at) => Self::AtOrAfter(MillisSinceEpoch(at)),
            WireDate::Before(at) => Self::Before(MillisSinceEpoch(at)),
        }
    }
}

impl From<&StringExpression> for WireStrings {
    fn from(strings: &StringExpression) -> Self {
        use StringExpression as S;
        let b = |s: &S| Box::new(Self::from(s));
        match strings {
            S::Pattern(pattern) => {
                let kind = match pattern.as_ref() {
                    StringPattern::Exact(_) => "exact",
                    StringPattern::ExactI(_) => "exact-i",
                    StringPattern::Substring(_) => "substring",
                    StringPattern::SubstringI(_) => "substring-i",
                    StringPattern::Glob(_) => "glob",
                    StringPattern::GlobI(_) => "glob-i",
                    StringPattern::Regex(_) => "regex",
                    StringPattern::RegexI(_) => "regex-i",
                };
                Self::Pattern {
                    kind: kind.to_owned(),
                    value: pattern.as_str().to_owned(),
                }
            }
            S::NotIn(inner) => Self::NotIn(b(inner)),
            S::Union(x, y) => Self::Union(b(x), b(y)),
            S::Intersection(x, y) => Self::Intersection(b(x), b(y)),
        }
    }
}

impl TryFrom<WireStrings> for StringExpression {
    type Error = ApiError;

    fn try_from(strings: WireStrings) -> ApiResult<Self> {
        use WireStrings as W;
        let b = |s: Box<W>| Self::try_from(*s).map(Box::new);
        Ok(match strings {
            W::Pattern { kind, value } => Self::pattern(
                StringPattern::from_str_kind(&value, &kind).map_err(ApiError::malformed)?,
            ),
            W::NotIn(inner) => Self::NotIn(b(inner)?),
            W::Union(x, y) => Self::Union(b(x)?, b(y)?),
            W::Intersection(x, y) => Self::Intersection(b(x)?, b(y)?),
        })
    }
}

/// globset writes the option into the expression it compiles a glob to.
fn ignores_case(pattern: &PathGlobPattern) -> bool {
    pattern.as_regex().starts_with("(?-u)(?i)")
}

fn glob(pattern: &str, ignore_case: bool) -> ApiResult<Box<PathGlobPattern>> {
    let parsed = if ignore_case {
        PathGlobPattern::parse_i(pattern)
    } else {
        PathGlobPattern::parse(pattern)
    };
    parsed.map(Box::new).map_err(ApiError::malformed)
}

impl From<&FilesetExpression> for WireFileset {
    fn from(files: &FilesetExpression) -> Self {
        use FilesetExpression as F;
        let b = |f: &F| Box::new(Self::from(f));
        match files {
            F::None => Self::None,
            F::All => Self::All,
            F::Pattern(FilePattern::FilePath(path)) => Self::FilePath(path_to_wire(path)),
            F::Pattern(FilePattern::PrefixPath(path)) => Self::PrefixPath(path_to_wire(path)),
            F::Pattern(FilePattern::FileGlob { dir, pattern }) => Self::FileGlob {
                dir: path_to_wire(dir),
                pattern: pattern.as_str().to_owned(),
                ignore_case: ignores_case(pattern),
            },
            F::Pattern(FilePattern::PrefixGlob { dir, pattern }) => Self::PrefixGlob {
                dir: path_to_wire(dir),
                pattern: pattern.as_str().to_owned(),
                ignore_case: ignores_case(pattern),
            },
            F::UnionAll(all) => Self::UnionAll(all.iter().map(Self::from).collect()),
            F::Intersection(x, y) => Self::Intersection(b(x), b(y)),
            F::Difference(x, y) => Self::Difference(b(x), b(y)),
        }
    }
}

impl TryFrom<WireFileset> for FilesetExpression {
    type Error = ApiError;

    fn try_from(files: WireFileset) -> ApiResult<Self> {
        use WireFileset as W;
        let b = |f: Box<W>| Self::try_from(*f).map(Box::new);
        Ok(match files {
            W::None => Self::None,
            W::All => Self::All,
            W::FilePath(path) => Self::Pattern(FilePattern::FilePath(path_from_wire(&path)?)),
            W::PrefixPath(path) => Self::Pattern(FilePattern::PrefixPath(path_from_wire(&path)?)),
            W::FileGlob {
                dir,
                pattern,
                ignore_case,
            } => Self::Pattern(FilePattern::FileGlob {
                dir: path_from_wire(&dir)?,
                pattern: glob(&pattern, ignore_case)?,
            }),
            W::PrefixGlob {
                dir,
                pattern,
                ignore_case,
            } => Self::Pattern(FilePattern::PrefixGlob {
                dir: path_from_wire(&dir)?,
                pattern: glob(&pattern, ignore_case)?,
            }),
            W::UnionAll(all) => Self::UnionAll(
                all.into_iter()
                    .map(Self::try_from)
                    .collect::<ApiResult<_>>()?,
            ),
            W::Intersection(x, y) => Self::Intersection(b(x)?, b(y)?),
            W::Difference(x, y) => Self::Difference(b(x)?, b(y)?),
        })
    }
}
