//! Source-oriented Cypher syntax with byte spans.

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Span {
    pub start: usize,
    pub end: usize,
}

impl Span {
    pub const fn new(start: usize, end: usize) -> Self {
        Self { start, end }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Spanned<T> {
    pub value: T,
    pub span: Span,
}

impl<T> Spanned<T> {
    pub const fn new(value: T, span: Span) -> Self {
        Self { value, span }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Query {
    pub clauses: Vec<Spanned<Clause>>,
    pub unions: Vec<UnionBranch>,
    pub span: Span,
}

#[derive(Clone, Debug, PartialEq)]
pub struct UnionBranch {
    pub all: bool,
    pub clauses: Vec<Spanned<Clause>>,
    pub span: Span,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Clause {
    Match(MatchClause),
    Create(CreateClause),
    Merge(MergeClause),
    Set(SetClause),
    Remove(RemoveClause),
    Delete(DeleteClause),
    Unwind(UnwindClause),
    With(ProjectionClause),
    Return(ProjectionClause),
    Foreach(ForeachClause),
    Call(CallClause),
    /// `CALL { ... }` scoped subquery whose RETURN feeds the outer scope.
    CallSubquery(Box<Query>),
    CreateConstraint(CreateConstraintClause),
    DropConstraint(DropConstraintClause),
    ShowConstraints,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ConstraintKind {
    Unique,
    NotNull,
    NodeKey,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CreateConstraintClause {
    pub name: Option<Spanned<String>>,
    pub if_not_exists: bool,
    pub label: Spanned<String>,
    pub properties: Vec<Spanned<String>>,
    pub kind: ConstraintKind,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DropConstraintClause {
    pub name: Spanned<String>,
    pub if_exists: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct YieldItem {
    pub name: Spanned<String>,
    pub alias: Option<Spanned<String>>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CallClause {
    pub name: Spanned<String>,
    pub explicit_args: bool,
    pub arguments: Vec<Spanned<Expression>>,
    pub yield_all: bool,
    pub yields: Vec<YieldItem>,
    pub predicate: Option<Spanned<Expression>>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ForeachClause {
    pub variable: Spanned<String>,
    pub list: Spanned<Expression>,
    pub body: Vec<Spanned<Clause>>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CreateClause {
    pub paths: Pattern,
}

#[derive(Clone, Debug, PartialEq)]
pub struct MergeClause {
    /// The single pattern being merged: either the arrow form
    /// (`PatternElement::Path`) or the standalone role form
    /// (`PatternElement::Roles`). MERGE takes exactly one pattern, unlike
    /// CREATE's comma-separated `Pattern`.
    pub path: PatternElement,
    pub on_create: Vec<SetItem>,
    pub on_match: Vec<SetItem>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PropertyTarget {
    pub variable: Spanned<String>,
    pub entity: Option<Box<Spanned<Expression>>>,
    pub property: Spanned<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum SetItem {
    /// `SET n.prop = value`
    Property {
        target: PropertyTarget,
        value: Spanned<Expression>,
    },
    /// `SET n = value` — replaces every property.
    ReplaceEntity {
        variable: Spanned<String>,
        value: Spanned<Expression>,
    },
    /// `SET n += value` — merges properties, keeping the rest.
    MergeEntity {
        variable: Spanned<String>,
        value: Spanned<Expression>,
    },
    /// `SET n:Label1:Label2`
    Labels {
        variable: Spanned<String>,
        labels: Vec<Spanned<String>>,
    },
    /// `SET [x](role: player, ...)` — repoints the named roles of an
    /// already-bound relation. Unlike `RolePattern` (which creates), this
    /// carries no type list or property map: it only ever retargets roles on
    /// a relation bound elsewhere in the query.
    Roles {
        relation: Spanned<String>,
        roles: Vec<RoleArgument>,
        span: Span,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub struct SetClause {
    pub items: Vec<SetItem>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum RemoveItem {
    Property(PropertyTarget),
    Labels {
        variable: Spanned<String>,
        labels: Vec<Spanned<String>>,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub struct RemoveClause {
    pub items: Vec<RemoveItem>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DeleteClause {
    pub detach: bool,
    pub expressions: Vec<Spanned<Expression>>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct UnwindClause {
    pub expression: Spanned<Expression>,
    pub alias: Spanned<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct MatchClause {
    pub optional: bool,
    pub paths: Pattern,
    pub predicate: Option<Spanned<Expression>>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ShortestPathKind {
    Single,
    All,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PathPattern {
    pub variable: Option<Spanned<String>>,
    pub shortest_path: Option<ShortestPathKind>,
    pub start: NodePattern,
    pub steps: Vec<(RelationshipPattern, NodePattern)>,
    pub span: Span,
}

#[derive(Clone, Debug, PartialEq)]
pub struct NodePattern {
    pub variable: Option<Spanned<String>>,
    pub labels: Vec<Spanned<String>>,
    pub properties: Vec<(Spanned<String>, Spanned<Expression>)>,
    /// True when a `{...}` map was written, even if it was empty; some
    /// binder rules distinguish `(n)` from `(n {})`.
    pub has_property_map: bool,
    pub span: Span,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Direction {
    Outgoing,
    Incoming,
    Both,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RelationshipRange {
    pub min: Option<u32>,
    pub max: Option<u32>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct RelationshipPattern {
    pub variable: Option<Spanned<String>>,
    pub types: Vec<Spanned<String>>,
    pub direction: Direction,
    pub range: Option<Spanned<RelationshipRange>>,
    pub properties: Vec<(Spanned<String>, Spanned<Expression>)>,
    pub span: Span,
}

/// One comma-separated element of a MATCH or CREATE pattern.
///
/// The arrow form (`PathPattern`) and the standalone role form
/// (`RolePattern`) are different spellings of the same underlying relation;
/// the binder resolves both to role pairs. Task 12 only teaches the parser
/// the role spelling — binding it is a later task.
#[derive(Clone, Debug, PartialEq)]
pub enum PatternElement {
    Path(PathPattern),
    Roles(RolePattern),
}

impl PatternElement {
    pub fn span(&self) -> Span {
        match self {
            PatternElement::Path(path) => path.span,
            PatternElement::Roles(roles) => roles.span,
        }
    }
}

/// `[x:Transcription {year: 1387}](scribe: p, text: t, folio: f)`
#[derive(Clone, Debug, PartialEq)]
pub struct RolePattern {
    pub variable: Option<Spanned<String>>,
    pub types: Vec<Spanned<String>>,
    pub properties: Vec<(Spanned<String>, Spanned<Expression>)>,
    /// Source order, which is deliberately not declaration order: the
    /// binder does not require roles to appear in the order the relation
    /// type declared them.
    pub roles: Vec<RoleArgument>,
    pub span: Span,
}

#[derive(Clone, Debug, PartialEq)]
pub struct RoleArgument {
    pub name: Spanned<String>,
    pub player: Spanned<Expression>,
    pub span: Span,
}

/// A MATCH/CREATE pattern: a comma-separated list of path or role elements.
#[derive(Clone, Debug, PartialEq)]
pub struct Pattern {
    pub elements: Vec<PatternElement>,
    pub span: Span,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ProjectionClause {
    pub distinct: bool,
    pub items: Vec<ProjectionItem>,
    pub predicate: Option<Spanned<Expression>>,
    pub order_by: Vec<SortItem>,
    pub skip: Option<Spanned<Expression>>,
    pub limit: Option<Spanned<Expression>>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SortItem {
    pub expression: Spanned<Expression>,
    pub descending: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum ProjectionItem {
    All(Span),
    Expression {
        expression: Spanned<Expression>,
        alias: Option<Spanned<String>>,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub enum Literal {
    Null,
    Boolean(bool),
    Integer(i64),
    Real(f64),
    Text(String),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BinaryOperator {
    Or,
    Xor,
    And,
    Equal,
    NotEqual,
    Less,
    LessOrEqual,
    Greater,
    GreaterOrEqual,
    In,
    StartsWith,
    EndsWith,
    Contains,
    RegexMatch,
    /// Apache AGE agtype concatenation (`||`).
    Concat,
    Add,
    Subtract,
    Multiply,
    Divide,
    Modulo,
    Power,
    /// pgvector `<->` (L2 distance).
    VectorL2,
    /// pgvector `<=>` (cosine distance).
    VectorCosine,
    /// pgvector `<#>` (negative inner product).
    VectorInnerProduct,
    /// jsonb `->` (field/index access, JSON result).
    JsonGet,
    /// jsonb `->>` (field/index access, text result).
    JsonGetText,
    /// jsonb `#>` (path extraction).
    JsonPath,
    /// jsonb `#>>` (path extraction, text result).
    JsonPathText,
    /// jsonb `?` (key existence).
    JsonExists,
    /// jsonb `?|` (any key exists).
    JsonExistsAny,
    /// jsonb `?&` (all keys exist).
    JsonExistsAll,
    /// jsonb `@>` (contains).
    JsonContains,
    /// jsonb `<@` (contained by).
    JsonContainedBy,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UnaryOperator {
    Not,
    Negate,
    Plus,
    IsNull,
    IsNotNull,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum QuantifierKind {
    All,
    Any,
    None,
    Single,
}

#[derive(Clone, Debug, PartialEq)]
pub enum MapProjectionItem {
    AllProperties(Span),
    Property(Spanned<String>),
    Literal {
        key: Spanned<String>,
        value: Spanned<Expression>,
    },
    Variable(Spanned<String>),
}

#[derive(Clone, Debug, PartialEq)]
pub enum Expression {
    Literal(Literal),
    Variable(String),
    Parameter(String),
    Property {
        entity: Box<Spanned<Expression>>,
        name: Spanned<String>,
    },
    Binary {
        left: Box<Spanned<Expression>>,
        operator: BinaryOperator,
        right: Box<Spanned<Expression>>,
    },
    Unary {
        operator: UnaryOperator,
        operand: Box<Spanned<Expression>>,
    },
    Case {
        subject: Option<Box<Spanned<Expression>>>,
        branches: Vec<(Spanned<Expression>, Spanned<Expression>)>,
        default: Option<Box<Spanned<Expression>>>,
    },
    Quantifier {
        kind: QuantifierKind,
        variable: Spanned<String>,
        list: Box<Spanned<Expression>>,
        predicate: Box<Spanned<Expression>>,
    },
    /// `reduce(acc = init, x IN list | expr)` — a left fold over a list.
    Reduce {
        accumulator: Spanned<String>,
        initial: Box<Spanned<Expression>>,
        variable: Spanned<String>,
        list: Box<Spanned<Expression>>,
        expression: Box<Spanned<Expression>>,
    },
    PatternSubquery {
        count: bool,
        paths: Pattern,
        predicate: Option<Box<Spanned<Expression>>>,
    },
    QuerySubquery {
        count: bool,
        query: Box<Query>,
    },
    PatternPredicate {
        path: Box<PathPattern>,
    },
    HasLabels {
        operand: Box<Spanned<Expression>>,
        labels: Vec<Spanned<String>>,
    },
    Index {
        base: Box<Spanned<Expression>>,
        index: Box<Spanned<Expression>>,
    },
    Slice {
        base: Box<Spanned<Expression>>,
        from: Option<Box<Spanned<Expression>>>,
        to: Option<Box<Spanned<Expression>>>,
    },
    Cast {
        operand: Box<Spanned<Expression>>,
        type_name: Spanned<String>,
    },
    ListComprehension {
        variable: Spanned<String>,
        list: Box<Spanned<Expression>>,
        predicate: Option<Box<Spanned<Expression>>>,
        map: Option<Box<Spanned<Expression>>>,
    },
    PatternComprehension {
        path: Box<PathPattern>,
        predicate: Option<Box<Spanned<Expression>>>,
        projection: Box<Spanned<Expression>>,
    },
    MapProjection {
        variable: Spanned<String>,
        items: Vec<MapProjectionItem>,
    },
    Function {
        name: Spanned<String>,
        arguments: Vec<Spanned<Expression>>,
        distinct: bool,
        /// True for a `*` argument as in `count(*)`.
        star: bool,
    },
    List(Vec<Spanned<Expression>>),
    Map(Vec<(Spanned<String>, Spanned<Expression>)>),
}

/// A parsed `CREATE GRAPH` statement.
///
/// This is source syntax only: physical names left unspecified here are
/// inferred during lowering, not during parsing, so a caller inspecting the
/// AST sees exactly what was written.
#[derive(Clone, Debug, PartialEq)]
pub struct GraphDdl {
    pub name: Spanned<String>,
    pub nodes: Vec<NodeDecl>,
    pub relations: Vec<RelationDecl>,
    pub span: Span,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ColumnDecl {
    pub name: Spanned<String>,
    /// Bare SQL type name as written (`TEXT`, `INTEGER`, ...). Emitted
    /// verbatim into `CREATE TABLE`; not interpreted here.
    pub column_type: Spanned<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct NodeDecl {
    pub name: Spanned<String>,
    /// `AS TABLE <t>`. `None` means "infer from `name`".
    pub table: Option<Spanned<String>>,
    /// `KEY <c>`. `None` means "infer".
    pub key: Option<Spanned<String>>,
    pub columns: Vec<ColumnDecl>,
    pub span: Span,
}

#[derive(Clone, Debug, PartialEq)]
pub struct RelationDecl {
    pub name: Spanned<String>,
    pub table: Option<Spanned<String>>,
    pub key: Option<Spanned<String>>,
    /// Property columns only. Role columns are derived from `roles`.
    pub columns: Vec<ColumnDecl>,
    pub roles: Vec<RoleDecl>,
    pub span: Span,
}

#[derive(Clone, Debug, PartialEq)]
pub struct RoleDecl {
    pub name: Spanned<String>,
    /// Node declaration this role's players are drawn from.
    pub target: Spanned<String>,
    /// `VIA <c>` — the endpoint column. `None` means "infer from the role
    /// name". Rejected during lowering for `MANY` roles, whose players live in
    /// a spill table rather than a column.
    pub via: Option<Spanned<String>>,
    pub many: bool,
    pub span: Span,
}
