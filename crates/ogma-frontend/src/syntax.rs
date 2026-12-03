//! Owned syntax projection at the Oxc/frontend boundary.
//!
//! This is a deliberately small transport view for the compiler. It preserves
//! syntax shape, lexical binding identities and source ranges, but contains no
//! Core IR instructions, CFG blocks, SSA values or backend semantics.

use oxc_ast::ast::{self, Program};
use oxc_ast_visit::{Visit, walk};
use oxc_span::GetSpan;
use oxc_syntax::scope::ScopeId;

use crate::{ResolvedFunction, SemanticSnapshot, SourceFile, SourceSpan};

/// Literal value represented in the M1 syntax subset.
#[derive(Clone, Debug, PartialEq)]
pub enum SyntaxLiteral {
    /// JavaScript null.
    Null,
    /// Boolean literal.
    Boolean(bool),
    /// ECMAScript Number literal.
    Number(f64),
    /// String literal after escape processing.
    String(String),
    /// BigInt decimal payload without the n suffix.
    Bigint(String),
}

/// Binary operator represented in the M1 syntax subset.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SyntaxBinaryOperator {
    /// JavaScript addition with dynamic coercion.
    Add,
    /// JavaScript numeric subtraction.
    Subtract,
    /// JavaScript numeric multiplication.
    Multiply,
    /// Strict equality.
    StrictEqual,
    /// Strict inequality.
    StrictNotEqual,
    /// Less-than.
    LessThan,
    /// Less-than or equal.
    LessThanOrEqual,
    /// Greater-than.
    GreaterThan,
    /// Greater-than or equal.
    GreaterThanOrEqual,
}

/// Short-circuit logical operator.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SyntaxLogicalOperator {
    /// Logical OR.
    Or,
    /// Logical AND.
    And,
    /// Nullish coalescing.
    Coalesce,
}

/// Unary operator represented in the M1 syntax subset.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SyntaxUnaryOperator {
    /// Logical negation.
    LogicalNot,
    /// JavaScript typeof.
    Typeof,
    /// Unary numeric negation.
    Negate,
    /// Unary numeric plus.
    Positive,
}

/// Compound assignment operator in the supported syntax subset.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SyntaxCompoundAssignmentOperator {
    /// Addition assignment (+=).
    Add,
}

/// Prefix or postfix update operation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SyntaxUpdateOperator {
    /// Increment by one.
    Increment,
    /// Decrement by one.
    Decrement,
}

/// Property key for a member read or write.
#[derive(Clone, Debug, PartialEq)]
pub enum SyntaxMemberKey {
    /// Static identifier property key.
    Static(String),
    /// Computed property key.
    Computed(Box<SyntaxExpression>),
}

/// Assignment target represented by the M1 syntax subset.
#[derive(Clone, Debug, PartialEq)]
pub enum SyntaxAssignmentTarget {
    /// Resolved or unresolved identifier target.
    Identifier {
        /// Identifier spelling.
        name: String,
        /// Resolved lexical binding identity.
        binding: Option<String>,
        /// Original source range.
        span: SourceSpan,
    },
    /// Property or element assignment target.
    Member {
        /// Base object expression.
        object: Box<SyntaxExpression>,
        /// Static or computed key.
        key: SyntaxMemberKey,
        /// Original source range.
        span: SourceSpan,
    },
    /// Syntax target outside the M1 subset.
    Unsupported {
        /// Stable syntax category.
        syntax: String,
        /// Original source range.
        span: SourceSpan,
    },
}

/// Expression projection retaining Oxc-resolved binding identities.
#[derive(Clone, Debug, PartialEq)]
pub enum SyntaxExpression {
    /// Literal.
    Literal {
        /// Literal payload.
        value: SyntaxLiteral,
        /// Original source range.
        span: SourceSpan,
    },
    /// The current ECMAScript this binding.
    This {
        /// Original source range.
        span: SourceSpan,
    },
    /// Identifier reference.
    Identifier {
        /// Identifier spelling.
        name: String,
        /// Resolved lexical binding, or None for a free/global name.
        binding: Option<String>,
        /// Original source range.
        span: SourceSpan,
    },
    /// Binary expression.
    Binary {
        /// Normalized operator.
        operator: SyntaxBinaryOperator,
        /// Left expression.
        left: Box<SyntaxExpression>,
        /// Right expression.
        right: Box<SyntaxExpression>,
        /// Original source range.
        span: SourceSpan,
    },
    /// Short-circuit logical expression.
    Logical {
        /// Operator.
        operator: SyntaxLogicalOperator,
        /// Left expression.
        left: Box<SyntaxExpression>,
        /// Right expression.
        right: Box<SyntaxExpression>,
        /// Original source range.
        span: SourceSpan,
    },
    /// Conditional expression.
    Conditional {
        /// Test expression.
        test: Box<SyntaxExpression>,
        /// Selected when test is truthy.
        consequent: Box<SyntaxExpression>,
        /// Selected when test is falsy.
        alternate: Box<SyntaxExpression>,
        /// Original source range.
        span: SourceSpan,
    },
    /// Unary expression.
    Unary {
        /// Normalized operator.
        operator: SyntaxUnaryOperator,
        /// Argument.
        argument: Box<SyntaxExpression>,
        /// Original source range.
        span: SourceSpan,
    },
    /// Function call.
    Call {
        /// Callee.
        callee: Box<SyntaxExpression>,
        /// Arguments in source order.
        arguments: Vec<SyntaxExpression>,
        /// Original source range.
        span: SourceSpan,
    },
    /// Constructor invocation.
    New {
        /// Constructor expression.
        callee: Box<SyntaxExpression>,
        /// Arguments in source order.
        arguments: Vec<SyntaxExpression>,
        /// Original source range.
        span: SourceSpan,
    },
    /// Array literal with dense, non-spread elements.
    Array {
        /// Elements in source order.
        elements: Vec<SyntaxExpression>,
        /// Original source range.
        span: SourceSpan,
    },
    /// Object literal with static data properties and spread properties.
    Object {
        /// Properties in source order.
        properties: Vec<SyntaxObjectProperty>,
        /// Original source range.
        span: SourceSpan,
    },
    /// Untagged template literal.
    Template {
        /// Cooked string segments; always one more than the expressions.
        quasis: Vec<String>,
        /// Substitution expressions in source order.
        expressions: Vec<SyntaxExpression>,
        /// Original source range.
        span: SourceSpan,
    },
    /// Property or element access.
    Member {
        /// Base object.
        object: Box<SyntaxExpression>,
        /// Property key.
        key: SyntaxMemberKey,
        /// Original source range.
        span: SourceSpan,
    },
    /// Simple assignment.
    Assign {
        /// Assignment target.
        target: SyntaxAssignmentTarget,
        /// Assigned value.
        value: Box<SyntaxExpression>,
        /// Original source range.
        span: SourceSpan,
    },
    /// Compound assignment with single-evaluation target semantics.
    CompoundAssign {
        /// Assignment target.
        target: SyntaxAssignmentTarget,
        /// Supported compound operator.
        operator: SyntaxCompoundAssignmentOperator,
        /// Right-hand side expression.
        value: Box<SyntaxExpression>,
        /// Original source range.
        span: SourceSpan,
    },
    /// Prefix/postfix update.
    Update {
        /// Update target.
        target: SyntaxAssignmentTarget,
        /// Increment or decrement.
        operator: SyntaxUpdateOperator,
        /// Prefix or postfix form.
        prefix: bool,
        /// Original source range.
        span: SourceSpan,
    },
    /// Closure construction.
    Function {
        /// Stable nested function identity.
        function: String,
        /// Captured binding identities.
        captures: Vec<String>,
        /// Original source range.
        span: SourceSpan,
    },
    /// Parenthesized expression.
    Parenthesized {
        /// Inner expression.
        expression: Box<SyntaxExpression>,
        /// Original source range.
        span: SourceSpan,
    },
    /// Syntax outside the currently lowered subset.
    Unsupported {
        /// Stable syntax category.
        syntax: String,
        /// Original source range.
        span: SourceSpan,
    },
}

/// Variable declaration kind.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SyntaxVariableKind {
    /// Function-scoped var.
    Var,
    /// Block-scoped let.
    Let,
    /// Immutable const.
    Const,
    /// Resource/other declaration not admitted by the M1 subset.
    Unsupported,
}

/// One simple identifier declarator.
#[derive(Clone, Debug, PartialEq)]
pub struct SyntaxDeclarator {
    /// Resolved declaration binding identity.
    pub binding: Option<String>,
    /// Declared identifier.
    pub name: String,
    /// Optional initializer expression.
    pub initializer: Option<SyntaxExpression>,
    /// Original declarator range.
    pub span: SourceSpan,
}

/// One supported object-literal property or spread.
#[derive(Clone, Debug, PartialEq)]
pub enum SyntaxObjectProperty {
    /// Ordinary own data property with a static key.
    Data {
        /// Property key.
        key: String,
        /// Property initializer.
        value: SyntaxExpression,
        /// Original source range.
        span: SourceSpan,
    },
    /// Copy enumerable own properties from another value.
    Spread {
        /// Source value.
        expression: SyntaxExpression,
        /// Original source range.
        span: SourceSpan,
    },
}

/// Instance method kind projected from an ECMAScript class.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SyntaxClassMethodKind {
    /// The class constructor method.
    Constructor,
    /// An ordinary prototype method.
    Method,
}

/// One supported, non-static class method.
#[derive(Clone, Debug, PartialEq)]
pub struct SyntaxClassMethod {
    /// Static property name.
    pub key: String,
    /// Stable function identity of the method body.
    pub function: String,
    /// Constructor or ordinary method.
    pub kind: SyntaxClassMethodKind,
    /// Original source range.
    pub span: SourceSpan,
}

/// One supported, non-static public class field.
#[derive(Clone, Debug, PartialEq)]
pub struct SyntaxClassField {
    /// Static property name.
    pub key: String,
    /// Optional field initializer.
    pub initializer: Option<SyntaxExpression>,
    /// Original source range.
    pub span: SourceSpan,
}

/// Initializer of a C-style for loop.
#[derive(Clone, Debug, PartialEq)]
pub enum SyntaxForInitializer {
    /// Variable declaration initializer.
    Variable {
        /// Declaration kind.
        kind: SyntaxVariableKind,
        /// Declarators in source order.
        declarations: Vec<SyntaxDeclarator>,
        /// Original source range.
        span: SourceSpan,
    },
    /// Expression initializer.
    Expression(SyntaxExpression),
}

/// Statement projection retaining lexical scope identities.
#[derive(Clone, Debug, PartialEq)]
#[allow(clippy::large_enum_variant)]
pub enum SyntaxStatement {
    /// Lexical block.
    Block {
        /// Oxc lexical scope identity, if present.
        scope: Option<String>,
        /// Nested statements in source order.
        body: Vec<SyntaxStatement>,
        /// Original source range.
        span: SourceSpan,
    },
    /// Variable declaration.
    Variable {
        /// Declaration kind.
        kind: SyntaxVariableKind,
        /// Declarators in source order.
        declarations: Vec<SyntaxDeclarator>,
        /// Original source range.
        span: SourceSpan,
    },
    /// Function declaration.
    FunctionDeclaration {
        /// Stable function identity.
        function: String,
        /// Binding in the enclosing lexical environment.
        binding: Option<String>,
        /// Declared name.
        name: String,
        /// Original source range.
        span: SourceSpan,
    },
    /// A class declaration without heritage, computed/private/static members or accessors.
    ClassDeclaration {
        /// Declared class name.
        name: String,
        /// Mutable lexical class binding.
        binding: Option<String>,
        /// Nearest enclosing Program/function environment.
        parent_function_scope: String,
        /// Instance constructor and methods.
        methods: Vec<SyntaxClassMethod>,
        /// Instance fields in declaration order.
        fields: Vec<SyntaxClassField>,
        /// Original source range.
        span: SourceSpan,
    },
    /// Expression statement.
    Expression {
        /// Expression value.
        expression: SyntaxExpression,
        /// Original source range.
        span: SourceSpan,
    },
    /// Conditional branch.
    If {
        /// Condition expression.
        test: SyntaxExpression,
        /// Consequent statement.
        consequent: Box<SyntaxStatement>,
        /// Optional alternate statement.
        alternate: Option<Box<SyntaxStatement>>,
        /// Original source range.
        span: SourceSpan,
    },
    /// while loop.
    While {
        /// Loop condition.
        test: SyntaxExpression,
        /// Loop body.
        body: Box<SyntaxStatement>,
        /// Original source range.
        span: SourceSpan,
    },
    /// C-style for loop.
    For {
        /// Loop lexical scope.
        scope: Option<String>,
        /// Optional initializer.
        initializer: Option<SyntaxForInitializer>,
        /// Optional condition.
        test: Option<SyntaxExpression>,
        /// Optional update expression.
        update: Option<SyntaxExpression>,
        /// Loop body.
        body: Box<SyntaxStatement>,
        /// Original source range.
        span: SourceSpan,
    },
    /// Synchronous for-of over the supported built-in iterable values.
    ForOf {
        /// Loop lexical scope.
        scope: Option<String>,
        /// Binding kind.
        kind: SyntaxVariableKind,
        /// Resolved loop binding.
        binding: Option<String>,
        /// Loop binding name.
        name: String,
        /// Iterable expression.
        iterable: SyntaxExpression,
        /// Loop body.
        body: Box<SyntaxStatement>,
        /// Original source range.
        span: SourceSpan,
    },
    /// Continue to the next loop iteration.
    Continue {
        /// Original source range.
        span: SourceSpan,
    },
    /// Exit the innermost loop.
    Break {
        /// Original source range.
        span: SourceSpan,
    },
    /// Return statement.
    Return {
        /// Optional returned expression.
        value: Option<SyntaxExpression>,
        /// Original source range.
        span: SourceSpan,
    },
    /// Throw statement.
    Throw {
        /// Thrown expression.
        value: SyntaxExpression,
        /// Original source range.
        span: SourceSpan,
    },
    /// Empty statement.
    Empty {
        /// Original source range.
        span: SourceSpan,
    },
    /// Syntax outside the currently lowered subset.
    Unsupported {
        /// Stable syntax category.
        syntax: String,
        /// Original source range.
        span: SourceSpan,
    },
}

/// A function or Program unit that can be lowered independently.
#[derive(Clone, Debug, PartialEq)]
pub struct ResolvedSyntaxFunction {
    /// Stable frontend function identity.
    pub id: String,
    /// Human-readable function name.
    pub name: String,
    /// Function lexical scope identity.
    pub scope: String,
    /// Enclosing Program/function scope identity.
    pub parent_function_scope: Option<String>,
    /// Simple parameter binding identities in source order.
    pub parameters: Vec<String>,
    /// Captured lexical binding identities.
    pub captures: Vec<String>,
    /// Function body in source order.
    pub body: Vec<SyntaxStatement>,
    /// Original function/Program source range.
    pub span: SourceSpan,
    /// Whether this function is an arrow function.
    pub is_arrow: bool,
    /// Whether this function is async.
    pub is_async: bool,
    /// Whether this function is a generator.
    pub is_generator: bool,
    /// Whether a named function expression has a private self-name binding.
    pub has_private_self_name: bool,
}

/// Import form supported by the static M1 module resolver.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SyntaxImportKind {
    /// Side-effect-only import statement.
    SideEffect,
    /// Default import.
    Default,
    /// Named import.
    Named,
    /// Namespace import.
    Namespace,
}

/// One statically declared module import.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SyntaxImport {
    /// Source specifier passed unchanged to the host resolver.
    pub source: String,
    /// Export name; absent for namespace and side-effect imports.
    pub imported: Option<String>,
    /// Local identifier spelling; absent for side-effect imports.
    pub local: Option<String>,
    /// Oxc-resolved local lexical binding identity.
    pub binding: Option<String>,
    /// Syntactic import form.
    pub kind: SyntaxImportKind,
    /// Original source range.
    pub span: SourceSpan,
}

/// Export declaration form.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SyntaxExportKind {
    /// Export of a local lexical binding.
    Local,
    /// Named re-export from another module.
    ReExport,
    /// Star export or namespace re-export.
    Star,
}

/// One statically declared module export.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SyntaxExport {
    /// Public export name, or star for an unaliased star export.
    pub exported: String,
    /// Local source binding name, when exported from this module.
    pub local: Option<String>,
    /// Local source binding identity, when exported from this module.
    pub binding: Option<String>,
    /// Source specifier for re-exports.
    pub source: Option<String>,
    /// Imported name for a named re-export; star denotes namespace export.
    pub imported: Option<String>,
    /// Export declaration form.
    pub kind: SyntaxExportKind,
    /// Original source range.
    pub span: SourceSpan,
}

/// Static module syntax that is valid JavaScript but outside the declared M1 subset.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SyntaxModuleUnsupported {
    /// Stable syntax category.
    pub syntax: String,
    /// Original source range.
    pub span: SourceSpan,
}

/// Owned static module declaration metadata.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SyntaxModule {
    /// Imports in source order.
    pub imports: Vec<SyntaxImport>,
    /// Exports in source order.
    pub exports: Vec<SyntaxExport>,
    /// Fail-closed module constructs outside the supported M1 subset.
    pub unsupported: Vec<SyntaxModuleUnsupported>,
}

/// Owned syntax transport. The compiler turns it into canonical Core IR v1.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ResolvedSyntaxProgram {
    /// Program unit followed by nested function units in source order.
    pub functions: Vec<ResolvedSyntaxFunction>,
    /// Static import/export declarations for Module goal source.
    pub module: SyntaxModule,
}

fn scope_id(scope: ScopeId) -> String {
    format!("scope_{}", scope.index())
}

fn resolved_function(scope: ScopeId, semantic: &SemanticSnapshot) -> Option<&ResolvedFunction> {
    let id = scope_id(scope);
    semantic
        .functions
        .iter()
        .find(|function| function.scope == id)
}

fn binding_id(symbol: Option<oxc_syntax::symbol::SymbolId>) -> Option<String> {
    symbol.map(|symbol| format!("binding_{}", symbol.index()))
}

fn resolved_reference(
    identifier: &ast::IdentifierReference<'_>,
    semantic: &SemanticSnapshot,
    source: &SourceFile,
) -> SyntaxExpression {
    let span = source.span(identifier.span.start as usize, identifier.span.end as usize);
    let binding = semantic
        .references
        .iter()
        .find(|reference| {
            reference.span.start_byte == span.start_byte && reference.span.end_byte == span.end_byte
        })
        .and_then(|reference| reference.binding.clone());
    SyntaxExpression::Identifier {
        name: identifier.name.as_str().to_owned(),
        binding,
        span,
    }
}

fn expression(
    node: &ast::Expression<'_>,
    semantic: &SemanticSnapshot,
    source: &SourceFile,
) -> SyntaxExpression {
    use ast::Expression as E;
    let node_span = node.span();
    let span = source.span(node_span.start as usize, node_span.end as usize);
    match node {
        E::NullLiteral(_) => SyntaxExpression::Literal {
            value: SyntaxLiteral::Null,
            span,
        },
        E::BooleanLiteral(literal) => SyntaxExpression::Literal {
            value: SyntaxLiteral::Boolean(literal.value),
            span,
        },
        E::NumericLiteral(literal) => SyntaxExpression::Literal {
            value: SyntaxLiteral::Number(literal.value),
            span,
        },
        E::StringLiteral(literal) => {
            let Some(value) = literal.value.as_str() else {
                return SyntaxExpression::Unsupported {
                    syntax: "string_literal_with_lone_surrogate".to_owned(),
                    span,
                };
            };
            SyntaxExpression::Literal {
                value: SyntaxLiteral::String(value.to_owned()),
                span,
            }
        }
        E::BigIntLiteral(literal) => SyntaxExpression::Literal {
            value: SyntaxLiteral::Bigint(literal.value.to_string()),
            span,
        },
        E::ThisExpression(_) => SyntaxExpression::This { span },
        E::Identifier(identifier) => resolved_reference(identifier, semantic, source),
        E::ParenthesizedExpression(parenthesized) => SyntaxExpression::Parenthesized {
            expression: Box::new(expression(&parenthesized.expression, semantic, source)),
            span,
        },
        E::BinaryExpression(binary) => {
            use oxc_syntax::operator::BinaryOperator as B;
            let (operator, left, right) = match binary.operator {
                B::Addition => (SyntaxBinaryOperator::Add, &binary.left, &binary.right),
                B::Subtraction => (SyntaxBinaryOperator::Subtract, &binary.left, &binary.right),
                B::Multiplication => (SyntaxBinaryOperator::Multiply, &binary.left, &binary.right),
                B::StrictEquality => (
                    SyntaxBinaryOperator::StrictEqual,
                    &binary.left,
                    &binary.right,
                ),
                B::StrictInequality => (
                    SyntaxBinaryOperator::StrictNotEqual,
                    &binary.left,
                    &binary.right,
                ),
                B::LessThan => (SyntaxBinaryOperator::LessThan, &binary.left, &binary.right),
                B::LessEqualThan => (
                    SyntaxBinaryOperator::LessThanOrEqual,
                    &binary.left,
                    &binary.right,
                ),
                B::GreaterThan => (
                    SyntaxBinaryOperator::GreaterThan,
                    &binary.left,
                    &binary.right,
                ),
                B::GreaterEqualThan => (
                    SyntaxBinaryOperator::GreaterThanOrEqual,
                    &binary.left,
                    &binary.right,
                ),
                _ => {
                    return SyntaxExpression::Unsupported {
                        syntax: format!("binary_operator:{}", binary.operator.as_str()),
                        span,
                    };
                }
            };
            SyntaxExpression::Binary {
                operator,
                left: Box::new(expression(left, semantic, source)),
                right: Box::new(expression(right, semantic, source)),
                span,
            }
        }
        E::LogicalExpression(logical) => {
            let operator = match logical.operator {
                oxc_syntax::operator::LogicalOperator::Or => SyntaxLogicalOperator::Or,
                oxc_syntax::operator::LogicalOperator::And => SyntaxLogicalOperator::And,
                oxc_syntax::operator::LogicalOperator::Coalesce => SyntaxLogicalOperator::Coalesce,
            };
            SyntaxExpression::Logical {
                operator,
                left: Box::new(expression(&logical.left, semantic, source)),
                right: Box::new(expression(&logical.right, semantic, source)),
                span,
            }
        }
        E::ConditionalExpression(conditional) => SyntaxExpression::Conditional {
            test: Box::new(expression(&conditional.test, semantic, source)),
            consequent: Box::new(expression(&conditional.consequent, semantic, source)),
            alternate: Box::new(expression(&conditional.alternate, semantic, source)),
            span,
        },
        E::UnaryExpression(unary) => {
            use oxc_syntax::operator::UnaryOperator as U;
            let operator = match unary.operator {
                U::LogicalNot => SyntaxUnaryOperator::LogicalNot,
                U::Typeof => SyntaxUnaryOperator::Typeof,
                U::UnaryNegation => SyntaxUnaryOperator::Negate,
                U::UnaryPlus => SyntaxUnaryOperator::Positive,
                _ => {
                    return SyntaxExpression::Unsupported {
                        syntax: format!("unary_operator:{:?}", unary.operator),
                        span,
                    };
                }
            };
            SyntaxExpression::Unary {
                operator,
                argument: Box::new(expression(&unary.argument, semantic, source)),
                span,
            }
        }
        E::ArrayExpression(array) => {
            let mut elements = Vec::with_capacity(array.elements.len());
            for element in &array.elements {
                let Some(value) = element.as_expression() else {
                    return SyntaxExpression::Unsupported {
                        syntax: "array_hole_or_spread".to_owned(),
                        span,
                    };
                };
                elements.push(expression(value, semantic, source));
            }
            SyntaxExpression::Array { elements, span }
        }
        E::ObjectExpression(object) => {
            let mut properties = Vec::with_capacity(object.properties.len());
            for property in &object.properties {
                match property {
                    ast::ObjectPropertyKind::ObjectProperty(property) => {
                        if property.kind != ast::PropertyKind::Init
                            || property.method
                            || property.computed
                        {
                            return SyntaxExpression::Unsupported {
                                syntax: "computed_method_or_accessor_object_property".to_owned(),
                                span: source
                                    .span(property.span.start as usize, property.span.end as usize),
                            };
                        }
                        let key = match &property.key {
                            ast::PropertyKey::StaticIdentifier(identifier) => {
                                identifier.name.as_str().to_owned()
                            }
                            ast::PropertyKey::StringLiteral(literal) => {
                                let Some(value) = literal.value.as_str() else {
                                    return SyntaxExpression::Unsupported {
                                        syntax: "object_key_with_lone_surrogate".to_owned(),
                                        span,
                                    };
                                };
                                value.to_owned()
                            }
                            _ => {
                                return SyntaxExpression::Unsupported {
                                    syntax: "computed_or_numeric_object_key".to_owned(),
                                    span: source.span(
                                        property.span.start as usize,
                                        property.span.end as usize,
                                    ),
                                };
                            }
                        };
                        properties.push(SyntaxObjectProperty::Data {
                            key,
                            value: expression(&property.value, semantic, source),
                            span: source
                                .span(property.span.start as usize, property.span.end as usize),
                        });
                    }
                    ast::ObjectPropertyKind::SpreadProperty(spread) => {
                        properties.push(SyntaxObjectProperty::Spread {
                            expression: expression(&spread.argument, semantic, source),
                            span: source.span(spread.span.start as usize, spread.span.end as usize),
                        });
                    }
                }
            }
            SyntaxExpression::Object { properties, span }
        }
        E::TemplateLiteral(template) => {
            let mut quasis = Vec::with_capacity(template.quasis.len());
            for quasi in &template.quasis {
                let Some(cooked) = quasi.value.cooked.as_ref().and_then(|value| value.as_str())
                else {
                    return SyntaxExpression::Unsupported {
                        syntax: "template_literal_invalid_or_non_utf8_segment".to_owned(),
                        span: source.span(quasi.span.start as usize, quasi.span.end as usize),
                    };
                };
                quasis.push(cooked.to_owned());
            }
            let expressions = template
                .expressions
                .iter()
                .map(|value| expression(value, semantic, source))
                .collect();
            SyntaxExpression::Template {
                quasis,
                expressions,
                span,
            }
        }
        E::NewExpression(new_expression) => {
            let mut arguments = Vec::with_capacity(new_expression.arguments.len());
            for argument in &new_expression.arguments {
                let Some(value) = argument.as_expression() else {
                    return SyntaxExpression::Unsupported {
                        syntax: "spread_constructor_argument".to_owned(),
                        span,
                    };
                };
                arguments.push(expression(value, semantic, source));
            }
            SyntaxExpression::New {
                callee: Box::new(expression(&new_expression.callee, semantic, source)),
                arguments,
                span,
            }
        }
        E::CallExpression(call) if !call.optional => {
            let mut arguments = Vec::with_capacity(call.arguments.len());
            for argument in &call.arguments {
                let Some(value) = argument.as_expression() else {
                    return SyntaxExpression::Unsupported {
                        syntax: "spread_call_argument".to_owned(),
                        span,
                    };
                };
                arguments.push(expression(value, semantic, source));
            }
            SyntaxExpression::Call {
                callee: Box::new(expression(&call.callee, semantic, source)),
                arguments,
                span,
            }
        }
        E::StaticMemberExpression(member) if !member.optional => SyntaxExpression::Member {
            object: Box::new(expression(&member.object, semantic, source)),
            key: SyntaxMemberKey::Static(member.property.name.as_str().to_owned()),
            span,
        },
        E::ComputedMemberExpression(member) if !member.optional => SyntaxExpression::Member {
            object: Box::new(expression(&member.object, semantic, source)),
            key: SyntaxMemberKey::Computed(Box::new(expression(
                &member.expression,
                semantic,
                source,
            ))),
            span,
        },
        E::AssignmentExpression(assignment)
            if assignment.operator == oxc_syntax::operator::AssignmentOperator::Assign =>
        {
            SyntaxExpression::Assign {
                target: assignment_target(&assignment.left, semantic, source),
                value: Box::new(expression(&assignment.right, semantic, source)),
                span,
            }
        }
        E::AssignmentExpression(assignment)
            if assignment.operator == oxc_syntax::operator::AssignmentOperator::Addition =>
        {
            SyntaxExpression::CompoundAssign {
                target: assignment_target(&assignment.left, semantic, source),
                operator: SyntaxCompoundAssignmentOperator::Add,
                value: Box::new(expression(&assignment.right, semantic, source)),
                span,
            }
        }
        E::UpdateExpression(update) => SyntaxExpression::Update {
            target: simple_assignment_target(&update.argument, semantic, source),
            operator: match update.operator {
                oxc_syntax::operator::UpdateOperator::Increment => SyntaxUpdateOperator::Increment,
                oxc_syntax::operator::UpdateOperator::Decrement => SyntaxUpdateOperator::Decrement,
            },
            prefix: update.prefix,
            span,
        },
        E::FunctionExpression(function) => {
            let Some(scope) = function.scope_id.get() else {
                return SyntaxExpression::Unsupported {
                    syntax: "function_expression_without_scope".to_owned(),
                    span,
                };
            };
            let Some(resolved) = resolved_function(scope, semantic) else {
                return SyntaxExpression::Unsupported {
                    syntax: "function_expression_scope_missing".to_owned(),
                    span,
                };
            };
            if function.id.is_some() {
                return SyntaxExpression::Unsupported {
                    syntax: "named_function_expression_self_binding".to_owned(),
                    span,
                };
            }
            SyntaxExpression::Function {
                function: resolved.id.clone(),
                captures: resolved.captures.clone(),
                span,
            }
        }
        E::ArrowFunctionExpression(function) => {
            let Some(scope) = function.scope_id.get() else {
                return SyntaxExpression::Unsupported {
                    syntax: "arrow_function_without_scope".to_owned(),
                    span,
                };
            };
            let Some(resolved) = resolved_function(scope, semantic) else {
                return SyntaxExpression::Unsupported {
                    syntax: "arrow_function_scope_missing".to_owned(),
                    span,
                };
            };
            SyntaxExpression::Function {
                function: resolved.id.clone(),
                captures: resolved.captures.clone(),
                span,
            }
        }
        _ => SyntaxExpression::Unsupported {
            syntax: format!("expression:{:?}", std::mem::discriminant(node)),
            span,
        },
    }
}

fn assignment_target(
    node: &ast::AssignmentTarget<'_>,
    semantic: &SemanticSnapshot,
    source: &SourceFile,
) -> SyntaxAssignmentTarget {
    let Some(simple) = node.as_simple_assignment_target() else {
        return SyntaxAssignmentTarget::Unsupported {
            syntax: "destructuring_assignment_target".to_owned(),
            span: source.span(node.span().start as usize, node.span().end as usize),
        };
    };
    simple_assignment_target(simple, semantic, source)
}

fn simple_assignment_target(
    node: &ast::SimpleAssignmentTarget<'_>,
    semantic: &SemanticSnapshot,
    source: &SourceFile,
) -> SyntaxAssignmentTarget {
    let ast_span = node.span();
    let span = source.span(ast_span.start as usize, ast_span.end as usize);
    match node {
        ast::SimpleAssignmentTarget::AssignmentTargetIdentifier(identifier) => {
            let identifier_span =
                source.span(identifier.span.start as usize, identifier.span.end as usize);
            let binding = semantic
                .references
                .iter()
                .find(|reference| {
                    reference.span.start_byte == identifier_span.start_byte
                        && reference.span.end_byte == identifier_span.end_byte
                })
                .and_then(|reference| reference.binding.clone());
            SyntaxAssignmentTarget::Identifier {
                name: identifier.name.as_str().to_owned(),
                binding,
                span,
            }
        }
        ast::SimpleAssignmentTarget::StaticMemberExpression(member) if !member.optional => {
            SyntaxAssignmentTarget::Member {
                object: Box::new(expression(&member.object, semantic, source)),
                key: SyntaxMemberKey::Static(member.property.name.as_str().to_owned()),
                span,
            }
        }
        ast::SimpleAssignmentTarget::ComputedMemberExpression(member) if !member.optional => {
            SyntaxAssignmentTarget::Member {
                object: Box::new(expression(&member.object, semantic, source)),
                key: SyntaxMemberKey::Computed(Box::new(expression(
                    &member.expression,
                    semantic,
                    source,
                ))),
                span,
            }
        }
        _ => SyntaxAssignmentTarget::Unsupported {
            syntax: "assignment_target".to_owned(),
            span,
        },
    }
}

fn declaration_kind(kind: ast::VariableDeclarationKind) -> SyntaxVariableKind {
    match kind {
        ast::VariableDeclarationKind::Var => SyntaxVariableKind::Var,
        ast::VariableDeclarationKind::Let => SyntaxVariableKind::Let,
        ast::VariableDeclarationKind::Const => SyntaxVariableKind::Const,
        ast::VariableDeclarationKind::Using | ast::VariableDeclarationKind::AwaitUsing => {
            SyntaxVariableKind::Unsupported
        }
    }
}

fn variable_declaration(
    node: &ast::VariableDeclaration<'_>,
    semantic: &SemanticSnapshot,
    source: &SourceFile,
) -> (SyntaxVariableKind, Vec<SyntaxDeclarator>, SourceSpan) {
    let ast_span = node.span();
    let span = source.span(ast_span.start as usize, ast_span.end as usize);
    let declarations = node
        .declarations
        .iter()
        .map(|declarator| {
            let decl_span =
                source.span(declarator.span.start as usize, declarator.span.end as usize);
            match &declarator.id {
                ast::BindingPattern::BindingIdentifier(identifier) => SyntaxDeclarator {
                    binding: binding_id(identifier.symbol_id.get()),
                    name: identifier.name.as_str().to_owned(),
                    initializer: declarator
                        .init
                        .as_ref()
                        .map(|init| expression(init, semantic, source)),
                    span: decl_span,
                },
                _ => SyntaxDeclarator {
                    binding: None,
                    name: "<destructuring>".to_owned(),
                    initializer: declarator
                        .init
                        .as_ref()
                        .map(|init| expression(init, semantic, source)),
                    span: decl_span,
                },
            }
        })
        .collect();
    (declaration_kind(node.kind), declarations, span)
}

fn syntax_declaration(
    node: &ast::Declaration<'_>,
    semantic: &SemanticSnapshot,
    source: &SourceFile,
) -> SyntaxStatement {
    let ast_span = node.span();
    let span = source.span(ast_span.start as usize, ast_span.end as usize);
    match node {
        ast::Declaration::VariableDeclaration(declaration) => {
            let (kind, declarations, span) = variable_declaration(declaration, semantic, source);
            SyntaxStatement::Variable {
                kind,
                declarations,
                span,
            }
        }
        ast::Declaration::FunctionDeclaration(function) => {
            function_declaration(function, semantic, source)
        }
        ast::Declaration::ClassDeclaration(class) => class_declaration(class, semantic, source),
        _ => SyntaxStatement::Unsupported {
            syntax: format!("declaration:{:?}", std::mem::discriminant(node)),
            span,
        },
    }
}

fn syntax_statement(
    node: &ast::Statement<'_>,
    semantic: &SemanticSnapshot,
    source: &SourceFile,
) -> SyntaxStatement {
    use ast::Statement as S;
    let ast_span = node.span();
    let span = source.span(ast_span.start as usize, ast_span.end as usize);
    match node {
        S::EmptyStatement(_) => SyntaxStatement::Empty { span },
        S::BlockStatement(block) => SyntaxStatement::Block {
            scope: block.scope_id.get().map(scope_id),
            body: block
                .body
                .iter()
                .map(|item| syntax_statement(item, semantic, source))
                .collect(),
            span,
        },
        S::VariableDeclaration(declaration) => {
            let (kind, declarations, span) = variable_declaration(declaration, semantic, source);
            SyntaxStatement::Variable {
                kind,
                declarations,
                span,
            }
        }
        S::FunctionDeclaration(function) => function_declaration(function, semantic, source),
        S::ClassDeclaration(class) => class_declaration(class, semantic, source),
        S::ImportDeclaration(_)
        | S::ExportNamedDeclaration(_)
        | S::ExportFromDeclaration(_)
        | S::ExportAllDeclaration(_) => SyntaxStatement::Empty { span },
        S::ExportDeclaration(export) => syntax_declaration(&export.declaration, semantic, source),
        S::ExportDefaultDeclaration(export) => match &export.declaration {
            ast::ExportDefaultDeclarationKind::FunctionDeclaration(function) => {
                function_declaration(function, semantic, source)
            }
            _ => SyntaxStatement::Unsupported {
                syntax: "default_export_expression_or_class".to_owned(),
                span,
            },
        },
        S::ExpressionStatement(expression_statement) => SyntaxStatement::Expression {
            expression: expression(&expression_statement.expression, semantic, source),
            span,
        },
        S::IfStatement(if_statement) => SyntaxStatement::If {
            test: expression(&if_statement.test, semantic, source),
            consequent: Box::new(syntax_statement(&if_statement.consequent, semantic, source)),
            alternate: if_statement
                .alternate
                .as_ref()
                .map(|alternate| Box::new(syntax_statement(alternate, semantic, source))),
            span,
        },
        S::WhileStatement(loop_statement) => SyntaxStatement::While {
            test: expression(&loop_statement.test, semantic, source),
            body: Box::new(syntax_statement(&loop_statement.body, semantic, source)),
            span,
        },
        S::ForStatement(loop_statement) => {
            let initializer = loop_statement.init.as_ref().map(|init| match init {
                ast::ForStatementInit::VariableDeclaration(declaration) => {
                    let (kind, declarations, span) =
                        variable_declaration(declaration, semantic, source);
                    SyntaxForInitializer::Variable {
                        kind,
                        declarations,
                        span,
                    }
                }
                _ => init
                    .as_expression()
                    .map(|expression_node| {
                        SyntaxForInitializer::Expression(expression(
                            expression_node,
                            semantic,
                            source,
                        ))
                    })
                    .unwrap_or_else(|| {
                        SyntaxForInitializer::Expression(SyntaxExpression::Unsupported {
                            syntax: "for_initializer".to_owned(),
                            span,
                        })
                    }),
            });
            SyntaxStatement::For {
                scope: loop_statement.scope_id.get().map(scope_id),
                initializer,
                test: loop_statement
                    .test
                    .as_ref()
                    .map(|test| expression(test, semantic, source)),
                update: loop_statement
                    .update
                    .as_ref()
                    .map(|update| expression(update, semantic, source)),
                body: Box::new(syntax_statement(&loop_statement.body, semantic, source)),
                span,
            }
        }
        S::ForOfStatement(loop_statement) => {
            if loop_statement.r#await {
                return SyntaxStatement::Unsupported {
                    syntax: "for_await_of".to_owned(),
                    span,
                };
            }
            let (kind, declarations, declaration_span) = match &loop_statement.left {
                ast::ForStatementLeft::VariableDeclaration(declaration) => {
                    variable_declaration(declaration, semantic, source)
                }
                _ => {
                    return SyntaxStatement::Unsupported {
                        syntax: "for_of_assignment_target".to_owned(),
                        span,
                    };
                }
            };
            if declarations.len() != 1 || declarations[0].initializer.is_some() {
                return SyntaxStatement::Unsupported {
                    syntax: "for_of_requires_one_simple_binding".to_owned(),
                    span: declaration_span,
                };
            }
            let declaration = &declarations[0];
            SyntaxStatement::ForOf {
                scope: loop_statement.scope_id.get().map(scope_id),
                kind,
                binding: declaration.binding.clone(),
                name: declaration.name.clone(),
                iterable: expression(&loop_statement.right, semantic, source),
                body: Box::new(syntax_statement(&loop_statement.body, semantic, source)),
                span,
            }
        }
        S::ContinueStatement(_) => SyntaxStatement::Continue { span },
        S::BreakStatement(_) => SyntaxStatement::Break { span },
        S::ReturnStatement(return_statement) => SyntaxStatement::Return {
            value: return_statement
                .argument
                .as_ref()
                .map(|value| expression(value, semantic, source)),
            span,
        },
        S::ThrowStatement(throw_statement) => SyntaxStatement::Throw {
            value: expression(&throw_statement.argument, semantic, source),
            span,
        },
        _ => SyntaxStatement::Unsupported {
            syntax: format!("statement:{:?}", std::mem::discriminant(node)),
            span,
        },
    }
}

fn static_class_property_name(key: &ast::PropertyKey<'_>) -> Option<String> {
    match key {
        ast::PropertyKey::StaticIdentifier(identifier) => Some(identifier.name.as_str().to_owned()),
        _ => None,
    }
}

fn enclosing_function_scope(class_scope: &str, semantic: &SemanticSnapshot) -> Option<String> {
    let scopes: std::collections::HashMap<_, _> = semantic
        .scopes
        .iter()
        .map(|scope| (scope.id.as_str(), scope))
        .collect();
    let function_scopes: std::collections::HashSet<_> = semantic
        .functions
        .iter()
        .map(|function| function.scope.as_str())
        .collect();
    let mut current = Some(class_scope);
    while let Some(scope_id) = current {
        if function_scopes.contains(scope_id) {
            return Some(scope_id.to_owned());
        }
        current = scopes
            .get(scope_id)
            .and_then(|scope| scope.parent.as_deref());
    }
    None
}

fn class_declaration(
    node: &ast::Class<'_>,
    semantic: &SemanticSnapshot,
    source: &SourceFile,
) -> SyntaxStatement {
    let span = source.span(node.span.start as usize, node.span.end as usize);
    let Some(class_scope) = node.scope_id.get().map(scope_id) else {
        return SyntaxStatement::Unsupported {
            syntax: "class_scope_missing".to_owned(),
            span,
        };
    };
    let Some(parent_function_scope) = enclosing_function_scope(&class_scope, semantic) else {
        return SyntaxStatement::Unsupported {
            syntax: "class_parent_function_scope_missing".to_owned(),
            span,
        };
    };
    let Some(identifier) = node.id.as_ref() else {
        return SyntaxStatement::Unsupported {
            syntax: "anonymous_class_declaration".to_owned(),
            span,
        };
    };
    if node.heritage.is_some() || node.r#abstract || node.declare || !node.decorators.is_empty() {
        return SyntaxStatement::Unsupported {
            syntax: "class_heritage_abstract_or_decorators".to_owned(),
            span,
        };
    }

    let mut methods = Vec::new();
    let mut fields = Vec::new();
    for element in &node.body.body {
        match element {
            ast::ClassElement::MethodDefinition(method) => {
                if method.r#static
                    || method.computed
                    || method.optional
                    || method.r#override
                    || !method.decorators.is_empty()
                    || method.r#type != ast::MethodDefinitionType::MethodDefinition
                {
                    return SyntaxStatement::Unsupported {
                        syntax: "static_computed_or_decorated_class_method".to_owned(),
                        span: source.span(method.span.start as usize, method.span.end as usize),
                    };
                }
                let kind = match method.kind {
                    ast::MethodDefinitionKind::Constructor => SyntaxClassMethodKind::Constructor,
                    ast::MethodDefinitionKind::Method => SyntaxClassMethodKind::Method,
                    ast::MethodDefinitionKind::Get | ast::MethodDefinitionKind::Set => {
                        return SyntaxStatement::Unsupported {
                            syntax: "class_accessor_method".to_owned(),
                            span: source.span(method.span.start as usize, method.span.end as usize),
                        };
                    }
                };
                let Some(key) = static_class_property_name(&method.key) else {
                    return SyntaxStatement::Unsupported {
                        syntax: "computed_or_private_class_method".to_owned(),
                        span: source.span(method.span.start as usize, method.span.end as usize),
                    };
                };
                let Some(scope) = method.value.scope_id.get() else {
                    return SyntaxStatement::Unsupported {
                        syntax: "class_method_without_scope".to_owned(),
                        span: source.span(method.span.start as usize, method.span.end as usize),
                    };
                };
                let Some(function) = resolved_function(scope, semantic) else {
                    return SyntaxStatement::Unsupported {
                        syntax: "class_method_scope_missing".to_owned(),
                        span: source.span(method.span.start as usize, method.span.end as usize),
                    };
                };
                methods.push(SyntaxClassMethod {
                    key,
                    function: function.id.clone(),
                    kind,
                    span: source.span(method.span.start as usize, method.span.end as usize),
                });
            }
            ast::ClassElement::PropertyDefinition(property) => {
                if property.r#static
                    || property.computed
                    || property.declare
                    || property.definite
                    || !property.decorators.is_empty()
                    || property.r#type != ast::PropertyDefinitionType::PropertyDefinition
                {
                    return SyntaxStatement::Unsupported {
                        syntax: "static_computed_or_decorated_class_field".to_owned(),
                        span: source.span(property.span.start as usize, property.span.end as usize),
                    };
                }
                let Some(key) = static_class_property_name(&property.key) else {
                    return SyntaxStatement::Unsupported {
                        syntax: "computed_or_private_class_field".to_owned(),
                        span: source.span(property.span.start as usize, property.span.end as usize),
                    };
                };
                fields.push(SyntaxClassField {
                    key,
                    initializer: property
                        .value
                        .as_ref()
                        .map(|value| expression(value, semantic, source)),
                    span: source.span(property.span.start as usize, property.span.end as usize),
                });
            }
            _ => {
                return SyntaxStatement::Unsupported {
                    syntax: "unsupported_class_element".to_owned(),
                    span,
                };
            }
        }
    }

    SyntaxStatement::ClassDeclaration {
        name: identifier.name.as_str().to_owned(),
        binding: binding_id(identifier.symbol_id.get()),
        parent_function_scope,
        methods,
        fields,
        span,
    }
}

fn function_declaration(
    node: &ast::Function<'_>,
    semantic: &SemanticSnapshot,
    source: &SourceFile,
) -> SyntaxStatement {
    let ast_span = node.span();
    let span = source.span(ast_span.start as usize, ast_span.end as usize);
    let Some(scope) = node.scope_id.get() else {
        return SyntaxStatement::Unsupported {
            syntax: "function_declaration_without_scope".to_owned(),
            span,
        };
    };
    let Some(function) = resolved_function(scope, semantic) else {
        return SyntaxStatement::Unsupported {
            syntax: "function_declaration_scope_missing".to_owned(),
            span,
        };
    };
    let id = node.id.as_ref();
    SyntaxStatement::FunctionDeclaration {
        function: function.id.clone(),
        binding: id.and_then(|identifier| binding_id(identifier.symbol_id.get())),
        name: id
            .map(|identifier| identifier.name.as_str().to_owned())
            .unwrap_or_default(),
        span,
    }
}

struct FunctionCollector<'s> {
    source: &'s SourceFile,
    semantic: &'s SemanticSnapshot,
    functions: Vec<ResolvedSyntaxFunction>,
}

impl<'a> Visit<'a> for FunctionCollector<'_> {
    fn visit_function(&mut self, node: &ast::Function<'a>, flags: oxc_syntax::scope::ScopeFlags) {
        let span = self
            .source
            .span(node.span.start as usize, node.span.end as usize);
        if let Some(scope) = node.scope_id.get()
            && let Some(resolved) = resolved_function(scope, self.semantic)
        {
            let body = node
                .body
                .as_ref()
                .map(|body| {
                    body.statements
                        .iter()
                        .map(|statement| syntax_statement(statement, self.semantic, self.source))
                        .collect()
                })
                .unwrap_or_else(|| {
                    vec![SyntaxStatement::Unsupported {
                        syntax: "function_without_body".to_owned(),
                        span,
                    }]
                });
            self.functions.push(ResolvedSyntaxFunction {
                id: resolved.id.clone(),
                name: resolved.name.clone(),
                scope: resolved.scope.clone(),
                parent_function_scope: resolved.parent_function_scope.clone(),
                parameters: resolved.parameters.clone(),
                captures: resolved.captures.clone(),
                body,
                span: resolved.span,
                is_arrow: false,
                is_async: resolved.is_async,
                is_generator: resolved.is_generator,
                has_private_self_name: node.r#type == ast::FunctionType::FunctionExpression
                    && node.id.is_some(),
            });
        }
        walk::walk_function(self, node, flags);
    }

    fn visit_arrow_function_expression(&mut self, node: &ast::ArrowFunctionExpression<'a>) {
        if let Some(scope) = node.scope_id.get()
            && let Some(resolved) = resolved_function(scope, self.semantic)
        {
            let body = match &node.body {
                ast::ArrowFunctionBody::FunctionBody(body) => body
                    .statements
                    .iter()
                    .map(|statement| syntax_statement(statement, self.semantic, self.source))
                    .collect(),
                _ => node
                    .body
                    .as_expression()
                    .map(|value| {
                        vec![SyntaxStatement::Return {
                            value: Some(expression(value, self.semantic, self.source)),
                            span: self.source.span(
                                node.body.span().start as usize,
                                node.body.span().end as usize,
                            ),
                        }]
                    })
                    .unwrap_or_else(|| {
                        vec![SyntaxStatement::Unsupported {
                            syntax: "arrow_expression_body".to_owned(),
                            span: self
                                .source
                                .span(node.span.start as usize, node.span.end as usize),
                        }]
                    }),
            };
            self.functions.push(ResolvedSyntaxFunction {
                id: resolved.id.clone(),
                name: resolved.name.clone(),
                scope: resolved.scope.clone(),
                parent_function_scope: resolved.parent_function_scope.clone(),
                parameters: resolved.parameters.clone(),
                captures: resolved.captures.clone(),
                body,
                span: resolved.span,
                is_arrow: true,
                is_async: resolved.is_async,
                is_generator: resolved.is_generator,
                has_private_self_name: false,
            });
        }
        walk::walk_arrow_function_expression(self, node);
    }
}

fn module_export_name(name: &ast::ModuleExportName<'_>) -> Option<String> {
    match name {
        ast::ModuleExportName::IdentifierName(identifier) => {
            Some(identifier.name.as_str().to_owned())
        }
        ast::ModuleExportName::IdentifierReference(identifier) => {
            Some(identifier.name.as_str().to_owned())
        }
        ast::ModuleExportName::StringLiteral(literal) => literal.value.as_str().map(str::to_owned),
    }
}

fn module_reference_binding(
    name: &ast::ModuleExportName<'_>,
    semantic: &SemanticSnapshot,
    source: &SourceFile,
) -> Option<String> {
    let ast::ModuleExportName::IdentifierReference(identifier) = name else {
        return None;
    };
    let span = source.span(identifier.span.start as usize, identifier.span.end as usize);
    semantic
        .references
        .iter()
        .find(|reference| {
            reference.span.start_byte == span.start_byte && reference.span.end_byte == span.end_byte
        })
        .and_then(|reference| reference.binding.clone())
}

fn module_source_specifier(literal: &ast::StringLiteral<'_>) -> Option<String> {
    literal.value.as_str().map(str::to_owned)
}

fn build_syntax_module(
    program: &Program<'_>,
    semantic: &SemanticSnapshot,
    source: &SourceFile,
) -> SyntaxModule {
    use ast::Statement as S;
    let mut module = SyntaxModule::default();

    for statement in &program.body {
        match statement {
            S::ImportDeclaration(import) => {
                let span = source.span(import.span.start as usize, import.span.end as usize);
                let Some(specifier) = module_source_specifier(&import.source) else {
                    module.unsupported.push(SyntaxModuleUnsupported {
                        syntax: "module_specifier_with_lone_surrogate".to_owned(),
                        span,
                    });
                    continue;
                };
                if import.phase.is_some()
                    || import.with_clause.is_some()
                    || import.import_kind != ast::ImportOrExportKind::Value
                {
                    module.unsupported.push(SyntaxModuleUnsupported {
                        syntax: "import_phase_attributes_or_type_only".to_owned(),
                        span,
                    });
                    continue;
                }
                let Some(specifiers) = &import.specifiers else {
                    module.imports.push(SyntaxImport {
                        source: specifier,
                        imported: None,
                        local: None,
                        binding: None,
                        kind: SyntaxImportKind::SideEffect,
                        span,
                    });
                    continue;
                };
                if specifiers.is_empty() {
                    module.imports.push(SyntaxImport {
                        source: specifier.clone(),
                        imported: None,
                        local: None,
                        binding: None,
                        kind: SyntaxImportKind::SideEffect,
                        span,
                    });
                }
                for item in specifiers {
                    match item {
                        ast::ImportDeclarationSpecifier::ImportDefaultSpecifier(item) => {
                            module.imports.push(SyntaxImport {
                                source: specifier.clone(),
                                imported: Some("default".to_owned()),
                                local: Some(item.local.name.as_str().to_owned()),
                                binding: binding_id(item.local.symbol_id.get()),
                                kind: SyntaxImportKind::Default,
                                span: source.span(item.span.start as usize, item.span.end as usize),
                            });
                        }
                        ast::ImportDeclarationSpecifier::ImportNamespaceSpecifier(item) => {
                            module.imports.push(SyntaxImport {
                                source: specifier.clone(),
                                imported: None,
                                local: Some(item.local.name.as_str().to_owned()),
                                binding: binding_id(item.local.symbol_id.get()),
                                kind: SyntaxImportKind::Namespace,
                                span: source.span(item.span.start as usize, item.span.end as usize),
                            });
                        }
                        ast::ImportDeclarationSpecifier::ImportSpecifier(item) => {
                            let item_span =
                                source.span(item.span.start as usize, item.span.end as usize);
                            if item.import_kind != ast::ImportOrExportKind::Value {
                                module.unsupported.push(SyntaxModuleUnsupported {
                                    syntax: "type_only_import_specifier".to_owned(),
                                    span: item_span,
                                });
                                continue;
                            }
                            let Some(imported) = module_export_name(&item.imported) else {
                                module.unsupported.push(SyntaxModuleUnsupported {
                                    syntax: "import_name_with_lone_surrogate".to_owned(),
                                    span: item_span,
                                });
                                continue;
                            };
                            module.imports.push(SyntaxImport {
                                source: specifier.clone(),
                                imported: Some(imported),
                                local: Some(item.local.name.as_str().to_owned()),
                                binding: binding_id(item.local.symbol_id.get()),
                                kind: SyntaxImportKind::Named,
                                span: item_span,
                            });
                        }
                    }
                }
            }
            S::ExportDeclaration(export) => {
                let span = source.span(export.span.start as usize, export.span.end as usize);
                match &export.declaration {
                    ast::Declaration::VariableDeclaration(declaration) => {
                        for item in &declaration.declarations {
                            let item_span =
                                source.span(item.span.start as usize, item.span.end as usize);
                            if let ast::BindingPattern::BindingIdentifier(identifier) = &item.id {
                                let name = identifier.name.as_str().to_owned();
                                module.exports.push(SyntaxExport {
                                    exported: name.clone(),
                                    local: Some(name),
                                    binding: binding_id(identifier.symbol_id.get()),
                                    source: None,
                                    imported: None,
                                    kind: SyntaxExportKind::Local,
                                    span: item_span,
                                });
                            } else {
                                module.unsupported.push(SyntaxModuleUnsupported {
                                    syntax: "destructured_export_declaration".to_owned(),
                                    span: item_span,
                                });
                            }
                        }
                    }
                    ast::Declaration::FunctionDeclaration(function) => {
                        let item_span =
                            source.span(function.span.start as usize, function.span.end as usize);
                        if let Some(identifier) = &function.id {
                            let name = identifier.name.as_str().to_owned();
                            module.exports.push(SyntaxExport {
                                exported: name.clone(),
                                local: Some(name),
                                binding: binding_id(identifier.symbol_id.get()),
                                source: None,
                                imported: None,
                                kind: SyntaxExportKind::Local,
                                span: item_span,
                            });
                        } else {
                            module.unsupported.push(SyntaxModuleUnsupported {
                                syntax: "anonymous_exported_function".to_owned(),
                                span: item_span,
                            });
                        }
                    }
                    _ => module.unsupported.push(SyntaxModuleUnsupported {
                        syntax: "unsupported_exported_declaration".to_owned(),
                        span,
                    }),
                }
            }
            S::ExportNamedDeclaration(export) => {
                let span = source.span(export.span.start as usize, export.span.end as usize);
                if export.export_kind != ast::ImportOrExportKind::Value {
                    module.unsupported.push(SyntaxModuleUnsupported {
                        syntax: "type_only_export".to_owned(),
                        span,
                    });
                    continue;
                }
                for item in &export.specifiers {
                    let item_span = source.span(item.span.start as usize, item.span.end as usize);
                    if item.export_kind != ast::ImportOrExportKind::Value {
                        module.unsupported.push(SyntaxModuleUnsupported {
                            syntax: "type_only_export_specifier".to_owned(),
                            span: item_span,
                        });
                        continue;
                    }
                    let (Some(exported), Some(local)) = (
                        module_export_name(&item.exported),
                        module_export_name(&item.local),
                    ) else {
                        module.unsupported.push(SyntaxModuleUnsupported {
                            syntax: "export_name_with_lone_surrogate".to_owned(),
                            span: item_span,
                        });
                        continue;
                    };
                    module.exports.push(SyntaxExport {
                        exported,
                        local: Some(local),
                        binding: module_reference_binding(&item.local, semantic, source),
                        source: None,
                        imported: None,
                        kind: SyntaxExportKind::Local,
                        span: item_span,
                    });
                }
            }
            S::ExportFromDeclaration(export) => {
                let span = source.span(export.span.start as usize, export.span.end as usize);
                let Some(specifier) = module_source_specifier(&export.source) else {
                    module.unsupported.push(SyntaxModuleUnsupported {
                        syntax: "module_specifier_with_lone_surrogate".to_owned(),
                        span,
                    });
                    continue;
                };
                if export.with_clause.is_some()
                    || export.export_kind != ast::ImportOrExportKind::Value
                {
                    module.unsupported.push(SyntaxModuleUnsupported {
                        syntax: "reexport_attributes_or_type_only".to_owned(),
                        span,
                    });
                    continue;
                }
                for item in &export.specifiers {
                    let item_span = source.span(item.span.start as usize, item.span.end as usize);
                    if item.export_kind != ast::ImportOrExportKind::Value {
                        module.unsupported.push(SyntaxModuleUnsupported {
                            syntax: "type_only_reexport_specifier".to_owned(),
                            span: item_span,
                        });
                        continue;
                    }
                    let (Some(exported), Some(imported)) = (
                        module_export_name(&item.exported),
                        module_export_name(&item.local),
                    ) else {
                        module.unsupported.push(SyntaxModuleUnsupported {
                            syntax: "reexport_name_with_lone_surrogate".to_owned(),
                            span: item_span,
                        });
                        continue;
                    };
                    module.exports.push(SyntaxExport {
                        exported,
                        local: None,
                        binding: None,
                        source: Some(specifier.clone()),
                        imported: Some(imported),
                        kind: SyntaxExportKind::ReExport,
                        span: item_span,
                    });
                }
            }
            S::ExportAllDeclaration(export) => {
                let span = source.span(export.span.start as usize, export.span.end as usize);
                let Some(specifier) = module_source_specifier(&export.source) else {
                    module.unsupported.push(SyntaxModuleUnsupported {
                        syntax: "module_specifier_with_lone_surrogate".to_owned(),
                        span,
                    });
                    continue;
                };
                if export.with_clause.is_some()
                    || export.export_kind != ast::ImportOrExportKind::Value
                {
                    module.unsupported.push(SyntaxModuleUnsupported {
                        syntax: "export_all_attributes_or_type_only".to_owned(),
                        span,
                    });
                    continue;
                }
                let exported = match &export.exported {
                    Some(name) => match module_export_name(name) {
                        Some(name) => name,
                        None => {
                            module.unsupported.push(SyntaxModuleUnsupported {
                                syntax: "namespace_export_name_with_lone_surrogate".to_owned(),
                                span,
                            });
                            continue;
                        }
                    },
                    None => "*".to_owned(),
                };
                module.exports.push(SyntaxExport {
                    exported,
                    local: None,
                    binding: None,
                    source: Some(specifier),
                    imported: Some("*".to_owned()),
                    kind: SyntaxExportKind::Star,
                    span,
                });
            }
            S::ExportDefaultDeclaration(export) => {
                let span = source.span(export.span.start as usize, export.span.end as usize);
                match &export.declaration {
                    ast::ExportDefaultDeclarationKind::FunctionDeclaration(function)
                        if function.id.is_some() =>
                    {
                        let identifier = function.id.as_ref().expect("guarded above");
                        let local = identifier.name.as_str().to_owned();
                        module.exports.push(SyntaxExport {
                            exported: "default".to_owned(),
                            local: Some(local),
                            binding: binding_id(identifier.symbol_id.get()),
                            source: None,
                            imported: None,
                            kind: SyntaxExportKind::Local,
                            span,
                        });
                    }
                    _ => module.unsupported.push(SyntaxModuleUnsupported {
                        syntax: "default_export_expression_or_anonymous_declaration".to_owned(),
                        span,
                    }),
                }
            }
            _ => {}
        }
    }

    module
}

fn qualify_id(prefix: &str, value: &mut String) {
    *value = format!("{prefix}{value}");
}

fn qualify_optional(prefix: &str, value: &mut Option<String>) {
    if let Some(value) = value {
        qualify_id(prefix, value);
    }
}

fn namespace_member_key(key: &mut SyntaxMemberKey, prefix: &str) {
    if let SyntaxMemberKey::Computed(expression) = key {
        namespace_expression(expression, prefix);
    }
}

fn namespace_assignment_target(target: &mut SyntaxAssignmentTarget, prefix: &str) {
    match target {
        SyntaxAssignmentTarget::Identifier { binding, .. } => qualify_optional(prefix, binding),
        SyntaxAssignmentTarget::Member { object, key, .. } => {
            namespace_expression(object, prefix);
            namespace_member_key(key, prefix);
        }
        SyntaxAssignmentTarget::Unsupported { .. } => {}
    }
}

fn namespace_expression(expression: &mut SyntaxExpression, prefix: &str) {
    match expression {
        SyntaxExpression::Literal { .. }
        | SyntaxExpression::This { .. }
        | SyntaxExpression::Unsupported { .. } => {}
        SyntaxExpression::Identifier { binding, .. } => qualify_optional(prefix, binding),
        SyntaxExpression::Binary { left, right, .. }
        | SyntaxExpression::Logical { left, right, .. } => {
            namespace_expression(left, prefix);
            namespace_expression(right, prefix);
        }
        SyntaxExpression::Conditional {
            test,
            consequent,
            alternate,
            ..
        } => {
            namespace_expression(test, prefix);
            namespace_expression(consequent, prefix);
            namespace_expression(alternate, prefix);
        }
        SyntaxExpression::Unary { argument, .. }
        | SyntaxExpression::Parenthesized {
            expression: argument,
            ..
        } => {
            namespace_expression(argument, prefix);
        }
        SyntaxExpression::Call {
            callee, arguments, ..
        }
        | SyntaxExpression::New {
            callee, arguments, ..
        } => {
            namespace_expression(callee, prefix);
            for argument in arguments {
                namespace_expression(argument, prefix);
            }
        }
        SyntaxExpression::Array { elements, .. } => {
            for element in elements {
                namespace_expression(element, prefix);
            }
        }
        SyntaxExpression::Object { properties, .. } => {
            for property in properties {
                match property {
                    SyntaxObjectProperty::Data { value, .. } => {
                        namespace_expression(value, prefix);
                    }
                    SyntaxObjectProperty::Spread { expression, .. } => {
                        namespace_expression(expression, prefix);
                    }
                }
            }
        }
        SyntaxExpression::Template { expressions, .. } => {
            for expression in expressions {
                namespace_expression(expression, prefix);
            }
        }
        SyntaxExpression::Member { object, key, .. } => {
            namespace_expression(object, prefix);
            namespace_member_key(key, prefix);
        }
        SyntaxExpression::Assign { target, value, .. }
        | SyntaxExpression::CompoundAssign { target, value, .. } => {
            namespace_assignment_target(target, prefix);
            namespace_expression(value, prefix);
        }
        SyntaxExpression::Update { target, .. } => namespace_assignment_target(target, prefix),
        SyntaxExpression::Function {
            function, captures, ..
        } => {
            qualify_id(prefix, function);
            for capture in captures {
                qualify_id(prefix, capture);
            }
        }
    }
}

fn namespace_declarators(declarations: &mut [SyntaxDeclarator], prefix: &str) {
    for declaration in declarations {
        qualify_optional(prefix, &mut declaration.binding);
        if let Some(initializer) = &mut declaration.initializer {
            namespace_expression(initializer, prefix);
        }
    }
}

fn namespace_statement(statement: &mut SyntaxStatement, prefix: &str) {
    match statement {
        SyntaxStatement::Block { scope, body, .. } => {
            qualify_optional(prefix, scope);
            for child in body {
                namespace_statement(child, prefix);
            }
        }
        SyntaxStatement::Variable { declarations, .. } => {
            namespace_declarators(declarations, prefix);
        }
        SyntaxStatement::FunctionDeclaration {
            function, binding, ..
        } => {
            qualify_id(prefix, function);
            qualify_optional(prefix, binding);
        }
        SyntaxStatement::ClassDeclaration {
            binding,
            parent_function_scope,
            methods,
            fields,
            ..
        } => {
            qualify_optional(prefix, binding);
            qualify_id(prefix, parent_function_scope);
            for method in methods {
                qualify_id(prefix, &mut method.function);
            }
            for field in fields {
                if let Some(initializer) = &mut field.initializer {
                    namespace_expression(initializer, prefix);
                }
            }
        }
        SyntaxStatement::Expression { expression, .. } => namespace_expression(expression, prefix),
        SyntaxStatement::If {
            test,
            consequent,
            alternate,
            ..
        } => {
            namespace_expression(test, prefix);
            namespace_statement(consequent, prefix);
            if let Some(alternate) = alternate {
                namespace_statement(alternate, prefix);
            }
        }
        SyntaxStatement::While { test, body, .. } => {
            namespace_expression(test, prefix);
            namespace_statement(body, prefix);
        }
        SyntaxStatement::For {
            scope,
            initializer,
            test,
            update,
            body,
            ..
        } => {
            qualify_optional(prefix, scope);
            if let Some(initializer) = initializer {
                match initializer {
                    SyntaxForInitializer::Variable { declarations, .. } => {
                        namespace_declarators(declarations, prefix);
                    }
                    SyntaxForInitializer::Expression(expression) => {
                        namespace_expression(expression, prefix);
                    }
                }
            }
            if let Some(test) = test {
                namespace_expression(test, prefix);
            }
            if let Some(update) = update {
                namespace_expression(update, prefix);
            }
            namespace_statement(body, prefix);
        }
        SyntaxStatement::ForOf {
            scope,
            binding,
            iterable,
            body,
            ..
        } => {
            qualify_optional(prefix, scope);
            qualify_optional(prefix, binding);
            namespace_expression(iterable, prefix);
            namespace_statement(body, prefix);
        }
        SyntaxStatement::Return { value, .. } => {
            if let Some(value) = value {
                namespace_expression(value, prefix);
            }
        }
        SyntaxStatement::Throw { value, .. } => namespace_expression(value, prefix),
        SyntaxStatement::Continue { .. }
        | SyntaxStatement::Break { .. }
        | SyntaxStatement::Empty { .. }
        | SyntaxStatement::Unsupported { .. } => {}
    }
}

/// Applies a stable source-derived namespace to module-local compiler identities.
pub(crate) fn namespace_syntax_program(program: &mut ResolvedSyntaxProgram, prefix: &str) {
    for function in &mut program.functions {
        qualify_id(prefix, &mut function.id);
        qualify_id(prefix, &mut function.scope);
        qualify_optional(prefix, &mut function.parent_function_scope);
        for parameter in &mut function.parameters {
            qualify_id(prefix, parameter);
        }
        for capture in &mut function.captures {
            qualify_id(prefix, capture);
        }
        for statement in &mut function.body {
            namespace_statement(statement, prefix);
        }
    }
    for import in &mut program.module.imports {
        qualify_optional(prefix, &mut import.binding);
    }
    for export in &mut program.module.exports {
        qualify_optional(prefix, &mut export.binding);
    }
}

/// Projects an Oxc AST into the frontend-owned M1 syntax transport.
pub(crate) fn build_syntax_program(
    program: &Program<'_>,
    source: &SourceFile,
    semantic: &SemanticSnapshot,
) -> ResolvedSyntaxProgram {
    let program_function = semantic
        .functions
        .iter()
        .find(|function| function.id == "fn_program");
    let module = build_syntax_module(program, semantic, source);
    let program_span = source.span(0, source.text().len());
    let program_body = program
        .body
        .iter()
        .map(|statement| syntax_statement(statement, semantic, source))
        .collect();
    let mut functions = vec![ResolvedSyntaxFunction {
        id: "fn_program".to_owned(),
        name: "<program>".to_owned(),
        scope: semantic.root_scope.clone(),
        parent_function_scope: None,
        parameters: Vec::new(),
        captures: Vec::new(),
        body: program_body,
        span: program_function
            .map(|function| function.span)
            .unwrap_or(program_span),
        is_arrow: false,
        is_async: false,
        is_generator: false,
        has_private_self_name: false,
    }];
    let mut collector = FunctionCollector {
        source,
        semantic,
        functions: Vec::new(),
    };
    collector.visit_program(program);
    collector.functions.sort_by_key(|function| {
        (
            function.span.start_byte,
            function.span.end_byte,
            function.id.clone(),
        )
    });
    functions.extend(collector.functions);
    ResolvedSyntaxProgram { functions, module }
}
