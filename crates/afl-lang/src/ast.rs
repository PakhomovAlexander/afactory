//! Borrowed, spanned syntax nodes. Numeric and string literals retain their exact
//! spellings so later validation can apply context-specific decoding and bounds.

use crate::Span;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Node<T> {
    pub span: Span,
    pub kind: T,
}

pub type Name<'s> = Node<&'s str>;
pub type Path<'s> = Node<Vec<Name<'s>>>;
pub type Declaration<'s> = Node<DeclarationKind<'s>>;
pub type Header<'s> = Node<HeaderKind<'s>>;
pub type Property<'s> = Node<PropertyKind<'s>>;
pub type Argument<'s> = Node<ArgumentKind<'s>>;
pub type Statement<'s> = Node<StatementKind<'s>>;
pub type Step<'s> = Node<StepKind<'s>>;
pub type Expression<'s> = Node<ExpressionKind<'s>>;
pub type Pattern<'s> = Node<PatternKind<'s>>;
pub type Type<'s> = Node<TypeKind<'s>>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Program<'s> {
    pub span: Span,
    pub version: Name<'s>,
    pub tool_contract: Option<Name<'s>>,
    pub declarations: Vec<Declaration<'s>>,
    /// Unresolved package operations can carry additional availability constraints.
    pub deferred: Vec<Node<DeferredFeature>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeferredFeature {
    Memory,
    Monitor,
    Grant,
    Obligation,
    ForBatch,
    Settled,
    HookEvent,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeclarationKind<'s> {
    Import {
        specifier: Name<'s>,
        alias: Name<'s>,
    },
    Defaults {
        package: Node<PackageRef<'s>>,
        properties: Vec<Property<'s>>,
    },
    Schema {
        name: Name<'s>,
        fields: Vec<Node<Field<'s>>>,
    },
    Agent(Agent<'s>),
    Tool(ToolDeclaration<'s>),
    Workflow {
        name: Name<'s>,
        body: WorkflowBody<'s>,
    },
    Monitor {
        name: Name<'s>,
        body: WorkflowBody<'s>,
    },
    Subflow {
        name: Name<'s>,
        params: Vec<Node<Field<'s>>>,
        result: Type<'s>,
        limits: Option<Header<'s>>,
        body: Block<'s>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageRef<'s> {
    pub namespace: Name<'s>,
    pub path: Path<'s>,
    pub version: Option<Name<'s>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Agent<'s> {
    pub name: Name<'s>,
    pub template: bool,
    pub from: Option<Name<'s>>,
    pub properties: Vec<Property<'s>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolDeclaration<'s> {
    Binding {
        name: Name<'s>,
        operation: Node<OperationRef<'s>>,
        properties: Vec<Property<'s>>,
    },
    List {
        name: Name<'s>,
        entries: Vec<Expression<'s>>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkflowBody<'s> {
    pub span: Span,
    pub headers: Vec<Header<'s>>,
    pub statements: Vec<Statement<'s>>,
    pub outputs: Option<Node<Vec<Property<'s>>>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeaderKind<'s> {
    Inputs(Vec<Node<Field<'s>>>),
    Policy(Vec<Node<Field<'s>>>),
    Limits(Vec<Property<'s>>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Field<'s> {
    pub name: Name<'s>,
    pub ty: Type<'s>,
    pub within: Option<Path<'s>>,
    pub default: Option<Expression<'s>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TypeKind<'s> {
    Named {
        path: Path<'s>,
        args: Vec<Node<TypeArgument<'s>>>,
    },
    Tuple(Vec<Type<'s>>),
    Union(Vec<Type<'s>>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TypeArgument<'s> {
    Type(Type<'s>),
    String(Name<'s>),
    Package(PackageRef<'s>),
    Extension(OperationRef<'s>),
    Range { start: Name<'s>, end: Name<'s> },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OperationRef<'s> {
    pub path: Path<'s>,
    pub version: Option<Name<'s>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PropertyKind<'s> {
    pub name: Name<'s>,
    pub value: Expression<'s>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArgumentKind<'s> {
    Named(PropertyKind<'s>),
    Positional(Expression<'s>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StatementKind<'s> {
    Let {
        name: Name<'s>,
        ty: Option<Type<'s>>,
        value: Expression<'s>,
    },
    Step {
        name: Name<'s>,
        step: Step<'s>,
    },
    Require {
        condition: Expression<'s>,
        failure: Node<Failure<'s>>,
    },
    Escalate(Expression<'s>),
    Dispatch(Dispatch<'s>),
    Memory {
        name: Name<'s>,
        ty: Type<'s>,
        properties: Vec<Property<'s>>,
    },
    Context {
        name: Name<'s>,
        properties: Vec<Property<'s>>,
    },
    Agent(Agent<'s>),
    Tool(ToolDeclaration<'s>),
    Hook {
        name: Name<'s>,
        event: Name<'s>,
        filter: Option<HookFilter<'s>>,
        workflow: Name<'s>,
        body: Block<'s>,
    },
    Cleanup {
        properties: Vec<Property<'s>>,
        body: Block<'s>,
    },
    Obligation {
        name: Name<'s>,
        properties: Vec<Property<'s>>,
        body: Block<'s>,
    },
    Monitor(Monitor<'s>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HookFilter<'s> {
    Properties(Vec<Property<'s>>),
    Expression(Expression<'s>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Monitor<'s> {
    pub name: Name<'s>,
    pub properties: Vec<Property<'s>>,
    pub grant: Option<Node<NamedProperties<'s>>>,
    pub handler: Option<Node<MonitorHandler<'s>>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NamedProperties<'s> {
    pub name: Name<'s>,
    pub properties: Vec<Property<'s>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MonitorHandler<'s> {
    pub event: Name<'s>,
    pub body: Block<'s>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StepKind<'s> {
    Call {
        target: Node<OperationRef<'s>>,
        args: Vec<Argument<'s>>,
        approval: Option<Node<Vec<Argument<'s>>>>,
    },
    Run(Vec<Argument<'s>>),
    Decide(Vec<Property<'s>>),
    Grant {
        args: Vec<Argument<'s>>,
        properties: Vec<Property<'s>>,
    },
    Parallel {
        properties: Vec<Property<'s>>,
        arms: Vec<Node<ParallelArm<'s>>>,
    },
    Revise {
        properties: Vec<Property<'s>>,
        body: Block<'s>,
    },
    ForBatch(ItemLoop<'s>),
    ForEach(ItemLoop<'s>),
    For {
        item: Name<'s>,
        source: Path<'s>,
        accumulator: Box<Node<Accumulator<'s>>>,
        properties: Vec<Property<'s>>,
        body: Block<'s>,
    },
    Dispatch(Dispatch<'s>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParallelArm<'s> {
    pub name: Name<'s>,
    pub optional: Option<Node<Vec<Property<'s>>>>,
    pub step: Step<'s>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ItemLoop<'s> {
    pub item: Name<'s>,
    pub source: Path<'s>,
    pub properties: Vec<Property<'s>>,
    pub body: Block<'s>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Accumulator<'s> {
    pub name: Name<'s>,
    pub ty: Type<'s>,
    pub initial: Expression<'s>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dispatch<'s> {
    pub kind: DispatchKind,
    pub subject: Box<Expression<'s>>,
    pub arms: Vec<Node<Arm<'s>>>,
    pub fallback: Option<Box<Block<'s>>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DispatchKind {
    Branch,
    Match,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Arm<'s> {
    pub guard: Guard<'s>,
    pub body: Block<'s>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Guard<'s> {
    Pattern(Pattern<'s>),
    When(Expression<'s>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PatternKind<'s> {
    Wildcard,
    Literal(Literal<'s>),
    Binding(Name<'s>),
    Some(Name<'s>),
    Constructor {
        name: Name<'s>,
        fields: Vec<Pattern<'s>>,
    },
    Alternatives(Vec<Pattern<'s>>),
}

pub type Block<'s> = Node<BlockBody<'s>>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockBody<'s> {
    pub statements: Vec<Statement<'s>>,
    pub exit: Option<Box<Node<Exit<'s>>>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Exit<'s> {
    Emit(Expression<'s>),
    Yield(Expression<'s>),
    Continue(Vec<Property<'s>>),
    Break(Vec<Property<'s>>),
    Abort(Expression<'s>),
    ReviseDispatch(Dispatch<'s>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExpressionKind<'s> {
    Literal(Literal<'s>),
    Name(Name<'s>),
    Operation(OperationRef<'s>),
    Group(Box<Expression<'s>>),
    Tuple(Vec<Expression<'s>>),
    List(Vec<Expression<'s>>),
    Record(Vec<Property<'s>>),
    Intrinsic {
        name: Name<'s>,
        argument: Option<Box<Expression<'s>>>,
    },
    Unary {
        operators: Vec<Node<UnaryOperator>>,
        operand: Box<Expression<'s>>,
    },
    /// Operators at one precedence level, applied from left to right.
    Binary {
        first: Box<Expression<'s>>,
        rest: Vec<BinaryOperand<'s>>,
    },
    Postfix {
        base: Box<Expression<'s>>,
        suffixes: Vec<Node<Postfix<'s>>>,
    },
    Dispatch(Dispatch<'s>),
    Quorum {
        count: Name<'s>,
        group: Path<'s>,
    },
    AllOf(Path<'s>),
    Failure(Node<Failure<'s>>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure<'s> {
    pub action: FailureAction,
    pub reason: Box<Expression<'s>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureAction {
    Cancel,
    Escalate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Literal<'s> {
    String(&'s str),
    Int(&'s str),
    Duration(&'s str),
    Size(&'s str),
    Bool(bool),
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnaryOperator {
    Not,
    Negate,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BinaryOperand<'s> {
    pub operator: Node<BinaryOperator>,
    pub operand: Expression<'s>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinaryOperator {
    Or,
    And,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    Is,
    Within,
    Add,
    Sub,
    Mul,
    Div,
    Rem,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Postfix<'s> {
    Member(Name<'s>),
    TupleIndex(Name<'s>),
    Call(Vec<Argument<'s>>),
    Index(Expression<'s>),
}
