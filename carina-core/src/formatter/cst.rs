//! Concrete Syntax Tree for formatting
//! Real syntax tokens and nodes; comments belong exclusively to the writer.

/// Source location information
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Span {
    pub start: usize,
    pub end: usize,
}

impl Span {
    pub fn new(start: usize, end: usize) -> Self {
        Self { start, end }
    }
}

/// A token with its text and position
#[derive(Debug, Clone)]
pub struct Token {
    pub text: String,
    pub span: Span,
    pub rule: Option<super::parser::Rule>,
}

impl Token {
    pub fn new(text: String, span: Span) -> Self {
        Self {
            text,
            span,
            rule: None,
        }
    }

    pub fn from_rule(text: String, span: Span, rule: super::parser::Rule) -> Self {
        Self {
            text,
            span,
            rule: Some(rule),
        }
    }
}

/// Node kinds constructed by the formatter's CST builder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeKind {
    File,
    UseExpr,
    BackendBlock,
    ProviderBlock,
    ArgumentsBlock,
    AttributesBlock,
    ExportsBlock,
    ArgumentsParam,
    ArgumentsParamBlock,
    ArgumentsParamAttr,
    ValidationBlockAttr,
    AttributesParam,
    ExportsParam,
    TypeExpr,
    LetBinding,
    LocalBinding,
    ModuleCall,
    AnonymousResource,
    ResourceExpr,
    ReadResourceExpr,
    UpstreamStateExpr,
    ProviderExpr,
    WaitExpr,
    WaitAttr,
    WaitUntilAttr,
    WaitTimeoutAttr,
    WaitDependsOnAttr,
    FnDef,
    FnParam,
    ForExpr,
    ForBinding,
    IfExpr,
    ElseClause,
    FieldAccess,
    IndexAccess,
    Attribute,
    NestedBlock,
    PipeExpr,
    ComposeExpr,
    PostfixExpr,
    Primary,
    FunctionCall,
    VariableRef,
    SubscriptedId,
    List,
    Map,
    MapEntry,
    // State block types
    ImportStateBlock,
    RemovedBlock,
    MovedBlock,
    ResourceAddress,
    ImportToAttr,
    ImportIdAttr,
    RemovedFromAttr,
    MovedFromAttr,
    MovedToAttr,
    // Validate expression (opaque)
    ValidateExpr,
    // Require statement
    RequireStatement,
}

/// CST node - preserves all source information
#[derive(Debug, Clone)]
pub struct CstNode {
    pub kind: NodeKind,
    pub span: Span,
    pub children: Vec<CstChild>,
}

impl CstNode {
    pub fn with_children(kind: NodeKind, span: Span, children: Vec<CstChild>) -> Self {
        Self {
            kind,
            span,
            children,
        }
    }
}

/// A real syntax child. Rules never receive comments or whitespace.
#[derive(Debug, Clone)]
pub enum CstChild {
    Node(CstNode),
    Token(Token),
}

impl CstChild {
    pub fn start(&self) -> usize {
        match self {
            Self::Node(node) => node.start(),
            Self::Token(token) => token.span.start,
        }
    }

    pub fn end(&self) -> usize {
        match self {
            Self::Node(node) => node.end(),
            Self::Token(token) => token.span.end,
        }
    }

    pub fn first_token(&self) -> Option<&Token> {
        match self {
            Self::Node(node) => node.children.iter().find_map(Self::first_token),
            Self::Token(token) => Some(token),
        }
    }
}

impl CstNode {
    pub fn start(&self) -> usize {
        self.children
            .first()
            .map_or(self.span.start, CstChild::start)
    }

    /// Pest's MapEntry span absorbs trivia and an optional comma. Layout gaps
    /// begin at the last value token, rather than at that syntactic span end.
    pub fn end(&self) -> usize {
        self.children
            .iter()
            .rev()
            .find(|child| {
                !(self.kind == NodeKind::MapEntry
                    && matches!(child, CstChild::Token(token) if token.text == ","))
            })
            .map_or(self.span.start, CstChild::end)
    }
}

/// The syntax tree and its independently owned comment writer.
#[derive(Debug)]
pub(super) struct Cst {
    pub root: CstNode,
    pub writer: super::writer::Writer,
}
