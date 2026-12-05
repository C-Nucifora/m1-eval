// SPDX-License-Identifier: GPL-3.0-or-later
//! The statement executor: walks an `m1-core` CST statement [`Node`](m1_core::Node) and applies
//! its effect to the evaluation context.
//!
//! Covered here (milestone M7):
//!
//! - [`AssignmentStatement`](m1_core::Kind::AssignmentStatement), including the
//!   compound read-then-write forms (`+= -= *= /= %= &= |= ^= <<= >>=`),
//! - [`ExpressionStatement`](m1_core::Kind::ExpressionStatement) — evaluated for
//!   its side effects (e.g. a Tier-3 IO call),
//! - [`IfStatement`](m1_core::Kind::IfStatement) with `else`/`else if` chains,
//! - [`WhenStatement`](m1_core::Kind::WhenStatement) over
//!   [`IsClause`](m1_core::Kind::IsClause)s matched against the subject's value,
//! - [`ExpandStatement`](m1_core::Kind::ExpandStatement) — the compile-time
//!   `Start..End` loop binding `$(VAR)` interpolations,
//! - [`LocalDeclaration`](m1_core::Kind::LocalDeclaration) — `local` and
//!   `static local` variables,
//! - [`Block`](m1_core::Kind::Block) — a sequence of statements, and
//! - [`exec_script`], which walks a `SourceFile`'s top-level statements.
//!
//! Execution is **fail-loud**: an unsupported statement kind, an unresolved write
//! target, or any failing sub-expression surfaces as an [`EvalError`] — a
//! statement never silently no-ops or guesses.
//!
//! ## Where a write lands
//!
//! An assignment target is either a function-local variable (a bare name that is
//! a known local), a `static local`, or a project channel/parameter addressed by
//! its canonical path. We classify the target path exactly as the expression
//! evaluator classifies a read, so `This.Output`, `Output`, and
//! `Root.Demo.Output` all address the same store slot. Identifier paths may
//! contain spaces; we only ever split on `.`.

use crate::error::EvalError;
use crate::expr::{self, EvalCtx, EvalRuntime, eval_with_runtime};
use crate::ident::{Target, classify};
use crate::value::Value;
use m1_core::{Field, Kind, Node};
use m1_typecheck::types::ValueType;
use m1_typecheck::types::declared_local_type;

/// Execute one statement node, applying its effect to `ctx`.
pub fn exec(node: &Node, ctx: &mut EvalCtx) -> Result<(), EvalError> {
    crate::syntax::validate(node, ctx.script_name)?;
    let mut runtime = EvalRuntime::from_public(ctx.dt);
    exec_with_runtime(node, ctx, &mut runtime)
}

/// Execute one statement at an explicit deterministic evaluator time.
///
/// This is the direct-call counterpart of the runner's timed execution path.
/// Stateful calls in `node` observe `time`; no hardware adapter is installed.
pub fn exec_at_time(
    node: &Node,
    ctx: &mut EvalCtx,
    time: crate::hardware::EvalTime,
) -> Result<(), EvalError> {
    crate::syntax::validate(node, ctx.script_name)?;
    let mut runtime = EvalRuntime::from_time(time);
    exec_with_runtime(node, ctx, &mut runtime)
}

pub(crate) fn exec_with_runtime(
    node: &Node,
    ctx: &mut EvalCtx,
    runtime: &mut EvalRuntime<'_>,
) -> Result<(), EvalError> {
    runtime.enter_node(ctx.script_name, node.byte_range().start)?;
    let result = match node.kind() {
        Kind::AssignmentStatement => exec_assignment(node, ctx, runtime),
        Kind::ExpressionStatement => exec_expression_statement(node, ctx, runtime),
        Kind::LocalDeclaration => exec_local_declaration(node, ctx, runtime),
        Kind::IfStatement => exec_if(node, ctx, runtime),
        Kind::WhenStatement => exec_when(node, ctx, runtime),
        Kind::ExpandStatement => exec_expand(node, ctx, runtime),
        Kind::Block => exec_block(node, ctx, runtime),
        // A bare `;` is a no-op.
        Kind::EmptyStatement => Ok(()),
        // Comments and the like are not statements; ignore non-statement trivia
        // when a caller hands them to us, but fail loud on a genuine unhandled
        // statement kind so nothing is silently skipped.
        other => Err(EvalError::UnsupportedConstruct {
            kind: format!("statement {other:?}"),
            at: node.byte_range().start,
        }),
    };
    runtime.evaluation_depth -= 1;
    result
}

/// Walk a `SourceFile` root, executing each top-level statement in source order.
/// Non-statement trivia (comments) between statements is skipped; every real
/// statement is executed. A failure in any statement aborts the script fail-loud.
pub fn exec_script(root: &Node, ctx: &mut EvalCtx) -> Result<(), EvalError> {
    let mut runtime = EvalRuntime::from_public(ctx.dt);
    exec_script_with_runtime(root, ctx, &mut runtime)
}

/// Execute a parsed script at an explicit deterministic evaluator time.
///
/// One runtime is shared by every statement and nested call in the script.
pub fn exec_script_at_time(
    root: &Node,
    ctx: &mut EvalCtx,
    time: crate::hardware::EvalTime,
) -> Result<(), EvalError> {
    let mut runtime = EvalRuntime::from_time(time);
    exec_script_with_runtime(root, ctx, &mut runtime)
}

pub(crate) fn exec_script_with_runtime(
    root: &Node,
    ctx: &mut EvalCtx,
    runtime: &mut EvalRuntime<'_>,
) -> Result<(), EvalError> {
    crate::syntax::validate(root, ctx.script_name)?;
    for child in root.children() {
        if is_statement(child.kind()) {
            exec_with_runtime(&child, ctx, runtime)?;
        }
    }
    Ok(())
}

/// Whether a node kind is one of the executable statement forms (so the script
/// and block walkers can skip braces, comments, and other non-statement trivia).
fn is_statement(kind: Kind) -> bool {
    matches!(
        kind,
        Kind::AssignmentStatement
            | Kind::ExpressionStatement
            | Kind::LocalDeclaration
            | Kind::IfStatement
            | Kind::WhenStatement
            | Kind::ExpandStatement
            | Kind::Block
            | Kind::EmptyStatement
    )
}

// ---- Task 20: assignment (incl. compound) + expression statement ----

/// Execute an assignment. The `target` field is the write destination (a local,
/// a `static local`, or a project channel/parameter path); the `value` field is
/// the right-hand-side expression. A compound operator (`+=`, …) reads the
/// current value, applies the operator, and writes the result back.
fn exec_assignment(
    node: &Node,
    ctx: &mut EvalCtx,
    runtime: &mut EvalRuntime<'_>,
) -> Result<(), EvalError> {
    let target = node
        .child_by_field(Field::Target)
        .ok_or_else(|| shape_err(node, "assignment target"))?;
    let value_node = node
        .child_by_field(Field::Value)
        .ok_or_else(|| shape_err(node, "assignment value"))?;
    let op = node
        .child_by_field(Field::Operator)
        .ok_or_else(|| shape_err(node, "assignment operator"))?;

    // Resolve where this assignment writes (and how to read it back for compound
    // forms): a local slot, a static-local slot, or a canonical channel path.
    let dest = resolve_target(&target, ctx)?;

    let rhs = eval_with_runtime(&value_node, ctx, runtime)?;

    // Plain `=` writes the rhs directly. A compound `op=` reads the current value
    // first, applies the corresponding binary operator, then writes the result.
    let final_value = if m1_core::is_compound_assign(op.kind()) {
        let current = read_dest(&dest, ctx)?;
        apply_compound(op.kind(), &current, &rhs)?
    } else {
        rhs
    };

    write_dest(&dest, final_value, ctx)?;
    Ok(())
}

/// Execute an expression statement: evaluate its inner expression purely for its
/// side effects (e.g. `Output.SetState(...)`, a Tier-3 IO call). The produced
/// value is discarded; any evaluation error surfaces fail-loud.
fn exec_expression_statement(
    node: &Node,
    ctx: &mut EvalCtx,
    runtime: &mut EvalRuntime<'_>,
) -> Result<(), EvalError> {
    // The single named child is the expression.
    let inner = node
        .named_children()
        .into_iter()
        .next()
        .ok_or_else(|| shape_err(node, "expression statement"))?;
    eval_with_runtime(&inner, ctx, runtime)?;
    Ok(())
}

/// A resolved assignment destination: where the value lives so we can read it
/// back (compound assignment) and write it.
enum Dest {
    /// A function-local variable, by name.
    Local(String),
    /// A `static local`, by its owning function symbol + variable name.
    Static { fn_symbol: String, var: String },
    /// A project channel/parameter, by canonical path.
    Channel(String),
    /// The current function frame's `Out` return slot (`Out = <expr>;`). The
    /// `Out` keyword is function-local and never a project symbol — `resolve`
    /// treats it as opaque — so it is special-cased here to land in the env
    /// out-slot, which `userfn::call` reads as the function's return value.
    Out,
}

/// Resolve an assignment target node into a [`Dest`]. The target is a path
/// expression (identifier or member); we flatten it, rewrite a leading `This`,
/// then classify it. A local name writes a local; a known `static local` name
/// writes the static slot; a project symbol writes its canonical channel path.
/// An unresolved target fails loud rather than inventing a new channel.
fn resolve_target(target: &Node, ctx: &mut EvalCtx) -> Result<Dest, EvalError> {
    let path = target_path(target)?;
    let rewritten = expr::rewrite_this(&path, ctx.group);
    let path = rewritten.as_deref().unwrap_or(&path);

    // The `Out` return-value object: a user function's `Out = <expr>;` assignment
    // writes the env out-slot, the value `userfn::call` reads back as the return.
    // `Out` is function-local (never a project symbol), so it is recognised here
    // before classification rather than failing loud as an unresolved target.
    if path == "Out" {
        return Ok(Dest::Out);
    }

    // A bare name that already names a `static local` of the current function is a
    // static write — this is how a `static local x` accumulator is updated.
    if let Some(fn_symbol) = ctx.fn_symbol
        && !path.contains('.')
        && ctx.env.get_static(fn_symbol, path).is_some()
    {
        return Ok(Dest::Static {
            fn_symbol: fn_symbol.to_string(),
            var: path.to_string(),
        });
    }

    match classify(path, ctx.group, ctx.fn_symbol, ctx.project, &ctx.env.locals) {
        Target::Local(name) => Ok(Dest::Local(name)),
        Target::Symbol(canon) => Ok(Dest::Channel(canon)),
        // Writing through a builtin object or an unresolved name is a fail-loud
        // error: the evaluator never invents a destination.
        Target::Builtin { object } => Err(EvalError::UnsupportedConstruct {
            kind: format!("assignment to builtin object {object:?}"),
            at: target.byte_range().start,
        }),
        Target::Unresolved => Err(EvalError::UnresolvedSymbol {
            name: path.to_string(),
        }),
    }
}

/// The dotted source path of an assignment target node: an identifier verbatim,
/// or a member expression flattened on `.`.
fn target_path(target: &Node) -> Result<String, EvalError> {
    match target.kind() {
        Kind::MemberExpression => expr::flatten_member(target),
        Kind::Identifier => Ok(target.text().to_string()),
        other => Err(EvalError::UnsupportedConstruct {
            kind: format!("assignment target {other:?}"),
            at: target.byte_range().start,
        }),
    }
}

/// Read the current value at a destination (for compound assignment). A local /
/// static / `Out` slot that has no current value is a fail-loud error — a compound
/// assignment that reads an unset slot cannot proceed. A channel reads through
/// [`expr::read_symbol`] so its read-back honours the same semantics as any other
/// channel read: a written/seeded value, else (in whole-project mode) the
/// channel's externally-driven startup default, else fail-loud `MissingInput`.
fn read_dest(dest: &Dest, ctx: &mut EvalCtx) -> Result<Value, EvalError> {
    match dest {
        Dest::Local(name) => {
            ctx.env
                .get_local(name)
                .cloned()
                .ok_or_else(|| EvalError::MissingInput {
                    channel: name.clone(),
                })
        }
        Dest::Static { fn_symbol, var } => {
            ctx.env
                .get_static(fn_symbol, var)
                .cloned()
                .ok_or_else(|| EvalError::MissingInput {
                    channel: var.clone(),
                })
        }
        Dest::Channel(canon) => expr::read_symbol(canon, ctx),
        Dest::Out => ctx
            .env
            .get_out()
            .cloned()
            .ok_or_else(|| EvalError::MissingInput {
                channel: "Out".to_string(),
            }),
    }
}

/// Write a value to a destination, recording channel writes into the trace.
fn write_dest(dest: &Dest, value: Value, ctx: &mut EvalCtx) -> Result<(), EvalError> {
    match dest {
        Dest::Local(name) => {
            let kind = existing_scalar_kind(ctx.env.get_local(name));
            let value = coerce_to_existing_kind(name, value, kind)?;
            ctx.env.set_local(name.clone(), value);
        }
        Dest::Static { fn_symbol, var } => {
            let kind = existing_scalar_kind(ctx.env.get_static(fn_symbol, var));
            let value = coerce_to_existing_kind(var, value, kind)?;
            ctx.env.set_static(fn_symbol, var, value);
        }
        Dest::Channel(canon) => {
            let value = expr::coerce_for_channel(canon, value, ctx.project)?;
            // A known project declaration is authoritative even if an old or
            // manually seeded environment slot has the wrong family. Retain an
            // existing exact kind only when the upstream type model cannot
            // identify the target family.
            let statically_directed = ctx.project.symbols().get(canon).is_some_and(|symbol| {
                symbol.value_type != ValueType::Unknown
                    || symbol.declared_type.as_deref().is_some_and(|declared| {
                        declared.eq_ignore_ascii_case("FixedPoint7dps")
                            || declared.eq_ignore_ascii_case("fixed7dps")
                    })
            });
            let kind = if statically_directed {
                None
            } else {
                existing_scalar_kind(ctx.env.get(canon))
            };
            let value = coerce_to_existing_kind(canon, value, kind)?;
            ctx.env.set(canon.clone(), value.clone());
            if let Some(trace) = ctx.trace.as_deref_mut() {
                trace.record_channel(canon.clone(), value);
            }
        }
        Dest::Out => {
            let return_symbol = ctx
                .fn_symbol
                .and_then(|path| ctx.project.symbols().get(path));
            let exact_return_kind = ctx.signature_m1_types.and_then(|types| {
                ctx.fn_symbol
                    .and_then(|function| types.return_kind(function))
            });
            let declared_return = return_symbol.and_then(|symbol| symbol.return_type);
            // With loader metadata present, no exact declared return means the
            // typechecker's Float was inferred. It may have come from a fixed
            // intrinsic, so retain the exact runtime family. Direct EvalCtx
            // users without that metadata retain the older unsigned-function
            // fallback, where `in_params = None` means no declared signature.
            let inferred_fixed = return_symbol.is_some_and(|symbol| {
                exact_return_kind.is_none()
                    && symbol.return_type == Some(ValueType::Float)
                    && matches!(&value, Value::M1(crate::value::M1Scalar::FixedPoint7dps(_)))
                    && (ctx.signature_m1_types.is_some() || symbol.in_params.is_none())
            });
            let value = match (exact_return_kind, declared_return) {
                (Some(kind), _) => {
                    expr::coerce_for_scalar_kind(ctx.fn_symbol.unwrap_or("Out"), value, kind)?
                }
                (None, Some(declared)) if !inferred_fixed => expr::coerce_for_declared_type(
                    ctx.fn_symbol.unwrap_or("Out"),
                    value,
                    declared,
                    ctx.project,
                )?,
                _ => value,
            };
            let statically_directed =
                exact_return_kind.is_some() || (declared_return.is_some() && !inferred_fixed);
            let kind = if statically_directed {
                None
            } else {
                existing_scalar_kind(ctx.env.get_out())
            };
            let value = coerce_to_existing_kind("Out", value, kind)?;
            // The return slot is function-local: write it, do not record a channel.
            ctx.env.set_out(value);
        }
    }
    Ok(())
}

fn existing_scalar_kind(value: Option<&Value>) -> Option<crate::value::M1ScalarKind> {
    match value {
        Some(Value::M1(scalar)) => Some(scalar.kind()),
        _ => None,
    }
}

fn coerce_to_existing_kind(
    target: &str,
    value: Value,
    kind: Option<crate::value::M1ScalarKind>,
) -> Result<Value, EvalError> {
    match kind {
        Some(kind) => expr::coerce_for_scalar_kind(target, value, kind),
        None => Ok(value),
    }
}

/// Apply a compound-assignment operator to the current value and the rhs. The
/// arithmetic/bitwise semantics match the expression evaluator's binary
/// operators (delegated through a fresh binary-op evaluation).
fn apply_compound(op: Kind, current: &Value, rhs: &Value) -> Result<Value, EvalError> {
    // Map each compound operator to its underlying binary operator, then reuse the
    // expression evaluator's binary semantics so the result typing/coercions stay
    // consistent (`numeric_join`, integral-only bitwise, div-by-zero handling).
    let binop = match op {
        Kind::PlusEq => Kind::Plus,
        Kind::MinusEq => Kind::Minus,
        Kind::StarEq => Kind::Star,
        Kind::SlashEq => Kind::Slash,
        Kind::PercentEq => Kind::Percent,
        Kind::AmpEq => Kind::Amp,
        Kind::PipeEq => Kind::Pipe,
        Kind::CaretEq => Kind::Caret,
        Kind::LtLtEq => Kind::LtLt,
        Kind::GtGtEq => Kind::GtGt,
        other => {
            return Err(EvalError::UnsupportedConstruct {
                kind: format!("compound assignment operator {other:?}"),
                at: 0,
            });
        }
    };
    expr::apply_binary_values(binop, current, rhs)
}

// ---- Task 21: if/else, when/is, expand/to, local/static local, block ----

/// Execute a block: each child statement in source order. Braces and trivia are
/// skipped via [`is_statement`].
fn exec_block(
    node: &Node,
    ctx: &mut EvalCtx,
    runtime: &mut EvalRuntime<'_>,
) -> Result<(), EvalError> {
    for child in node.children() {
        if is_statement(child.kind()) {
            exec_with_runtime(&child, ctx, runtime)?;
        }
    }
    Ok(())
}

/// Execute an `if`/`else if`/`else` chain. The `condition` must be boolean; when
/// true the `consequence` block runs, otherwise the `ElseClause` (a child node)
/// runs — its content is either a `Block` (plain `else`) or a nested
/// `IfStatement` (`else if`).
fn exec_if(node: &Node, ctx: &mut EvalCtx, runtime: &mut EvalRuntime<'_>) -> Result<(), EvalError> {
    let cond = node
        .child_by_field(Field::Condition)
        .ok_or_else(|| shape_err(node, "if condition"))?;
    let consequence = node
        .child_by_field(Field::Consequence)
        .ok_or_else(|| shape_err(node, "if consequence"))?;

    if eval_with_runtime(&cond, ctx, runtime)?.as_bool()? {
        return exec_with_runtime(&consequence, ctx, runtime);
    }

    // No `else if` matched the boolean: run the else clause if present.
    if let Some(else_clause) = node
        .children()
        .into_iter()
        .find(|c| c.kind() == Kind::ElseClause)
    {
        // The else clause wraps either a Block (`else { … }`) or a nested
        // IfStatement (`else if … { … }`). Execute whichever it carries.
        for child in else_clause.children() {
            match child.kind() {
                Kind::Block | Kind::IfStatement => {
                    return exec_with_runtime(&child, ctx, runtime);
                }
                _ => {}
            }
        }
    }
    Ok(())
}

/// Execute a `when (Subject) { is (Pattern) { … } … }`. The subject is evaluated
/// once; each `IsClause` is tried in order and the first whose pattern matches
/// the subject's value runs its body. A non-matching `when` runs no clause (no
/// fall-through). Patterns are enum members (`State.On`, `On`) compared against
/// the subject enum value, or a pattern list (`is (A or B)`).
fn exec_when(
    node: &Node,
    ctx: &mut EvalCtx,
    runtime: &mut EvalRuntime<'_>,
) -> Result<(), EvalError> {
    let subject_node = node
        .child_by_field(Field::Subject)
        .ok_or_else(|| shape_err(node, "when subject"))?;
    let subject = eval_with_runtime(&subject_node, ctx, runtime)?;

    for clause in node.children() {
        if clause.kind() != Kind::IsClause {
            continue;
        }
        let state = clause
            .child_by_field(Field::State)
            .ok_or_else(|| shape_err(&clause, "is-clause state"))?;
        if pattern_matches(&state, &subject, ctx, runtime)? {
            if let Some(body) = clause.child_by_field(Field::Body) {
                return exec_with_runtime(&body, ctx, runtime);
            }
            return Ok(());
        }
    }
    Ok(())
}

/// Whether an `is`-clause pattern matches the subject value. A single pattern is
/// an enum member (its last `.`-segment is the member name); a pattern list
/// (`is (A or B)`) matches if any of its member patterns match.
fn pattern_matches(
    pattern: &Node,
    subject: &Value,
    ctx: &mut EvalCtx,
    runtime: &mut EvalRuntime<'_>,
) -> Result<bool, EvalError> {
    if pattern.kind() == Kind::IsPatternList {
        for p in pattern.named_children() {
            if pattern_matches(&p, subject, ctx, runtime)? {
                return Ok(true);
            }
        }
        return Ok(false);
    }
    single_pattern_matches(pattern, subject, ctx, runtime)
}

/// Match one (non-list) pattern against the subject. Enum subjects compare by
/// member name (the pattern's trailing `.`-segment, e.g. `State.On` → `On`).
/// Boolean subjects accept the `True`/`False` patterns. Other subject kinds fall
/// back to evaluating the pattern as an expression and comparing equality.
fn single_pattern_matches(
    pattern: &Node,
    subject: &Value,
    ctx: &mut EvalCtx,
    runtime: &mut EvalRuntime<'_>,
) -> Result<bool, EvalError> {
    // The member-name spelling of the pattern: the last `.`-segment of its text.
    let pattern_text = pattern.text();
    let member = pattern_text
        .rsplit('.')
        .next()
        .unwrap_or(pattern_text)
        .trim();

    match subject {
        Value::Enum {
            member: subj_member,
            ..
        } => Ok(subj_member == member),
        Value::Bool(b) => match member {
            "True" | "true" => Ok(*b),
            "False" | "false" => Ok(!*b),
            _ => Ok(false),
        },
        // A numeric/string subject: compare against the pattern evaluated as an
        // expression. This keeps `when` usable for non-enum subjects without
        // guessing.
        _ => {
            let pat_value = eval_with_runtime(pattern, ctx, runtime)?;
            values_equal_loose(subject, &pat_value)
        }
    }
}

/// Loose equality used by non-enum `when` patterns: numeric-by-value, otherwise
/// direct. Mismatched kinds are simply not equal (a `when` clause that cannot
/// match is skipped, not an error).
fn values_equal_loose(a: &Value, b: &Value) -> Result<bool, EvalError> {
    match (a, b) {
        (Value::Bool(x), Value::Bool(y)) => Ok(x == y),
        (Value::Str(x), Value::Str(y)) => Ok(x == y),
        (Value::Enum { id: i1, member: m1 }, Value::Enum { id: i2, member: m2 }) => {
            Ok(i1 == i2 && m1 == m2)
        }
        (Value::M1(_), Value::M1(_)) => Ok(matches!(
            expr::apply_binary_values(Kind::Eq, a, b)?,
            Value::Bool(true)
        )),
        _ => Ok(false),
    }
}

/// Execute an `expand (VAR = Start to End) { body }` compile-time loop. The loop
/// variable takes each integer value from `Start` to `End` inclusive; for each
/// iteration the body is re-evaluated with `$(VAR)` interpolations substituted by
/// the current value. We substitute textually then re-parse the body so the
/// expanded identifiers resolve like ordinary source.
fn exec_expand(
    node: &Node,
    ctx: &mut EvalCtx,
    runtime: &mut EvalRuntime<'_>,
) -> Result<(), EvalError> {
    let var = node
        .child_by_field(Field::Variable)
        .ok_or_else(|| shape_err(node, "expand variable"))?;
    let start_node = node
        .child_by_field(Field::Start)
        .ok_or_else(|| shape_err(node, "expand start"))?;
    let end_node = node
        .child_by_field(Field::End)
        .ok_or_else(|| shape_err(node, "expand end"))?;
    let body = node
        .children()
        .into_iter()
        .find(|c| c.kind() == Kind::Block)
        .ok_or_else(|| shape_err(node, "expand body"))?;

    let var_name = var.text().trim().to_string();
    let start = expand_bound(&eval_with_runtime(&start_node, ctx, runtime)?)?;
    let end = expand_bound(&eval_with_runtime(&end_node, ctx, runtime)?)?;

    let at = runtime.source_offset(node.byte_range().start);
    let count = u64::from(start.abs_diff(end)) + 1;
    runtime
        .budget
        .as_mut()
        .iterations(count, ctx.script_name, at)?;
    let step = if start <= end { 1_i64 } else { -1_i64 };

    // Preserve any existing local that shadows the loop-variable name so we can
    // restore it after the loop (the loop variable is scoped to the expand body).
    let saved = ctx.env.get_local(&var_name).cloned();

    let result = (|| {
        for index in 0..count {
            let i = (i64::from(start) + step * index as i64) as i32;
            let (substituted, origin) =
                substitute_interpolation(&body, &var_name, i, ctx.script_name, at, runtime)?;
            ctx.env.set_local(var_name.clone(), Value::m1_integer(i));
            let cst = m1_core::parse(&substituted);
            let saved_origin = runtime.source_origin.replace(origin);
            let result = exec_expanded_root(&cst.root(), ctx, runtime);
            runtime.source_origin = saved_origin;
            result?;
        }
        Ok(())
    })();

    // Restore the prior local binding (or clear the loop var if there was none).
    match saved {
        Some(v) => ctx.env.set_local(var_name, v),
        None => {
            ctx.env.locals.remove(&var_name);
        }
    }
    result
}

/// Execute the statements of a re-parsed expand-body. The re-parsed source is a
/// brace-delimited block; its root is a `SourceFile` containing a `Block` (or the
/// statements directly). Run every statement found at the top level or inside a
/// single wrapping block.
fn exec_expanded_root(
    root: &Node,
    ctx: &mut EvalCtx,
    runtime: &mut EvalRuntime<'_>,
) -> Result<(), EvalError> {
    crate::syntax::validate_mapped(root, ctx.script_name, runtime.source_origin.as_deref())?;
    for child in root.children() {
        match child.kind() {
            k if is_statement(k) => exec_with_runtime(&child, ctx, runtime)?,
            _ => {}
        }
    }
    Ok(())
}

/// Substitute every `$(VAR)` occurrence in `src` with the current integer value.
/// M1's expand interpolation splices the loop value into identifiers/paths
/// (`Output$(i)` → `Output1`), so we replace the exact `$(VAR)` token text. Only
/// the named loop variable is substituted; other `$(...)` are left untouched.
fn substitute_interpolation(
    body: &Node,
    var: &str,
    value: i32,
    script: &str,
    at: usize,
    runtime: &mut EvalRuntime<'_>,
) -> Result<(String, Vec<usize>), EvalError> {
    let src = body.text();
    let needle = format!("$({var})");
    let replacement = value.to_string();
    let count = src.matches(&needle).count();
    let length = count
        .checked_mul(needle.len())
        .and_then(|removed| src.len().checked_sub(removed))
        .and_then(|remaining| count.checked_mul(replacement.len())?.checked_add(remaining));
    runtime.budget.as_mut().source_bytes(length, script, at)?;
    let length = length.expect("the source budget rejects length overflow");
    let mut output = String::with_capacity(length);
    let mut origin = Vec::with_capacity(length + 1);
    let base = body.byte_range().start;
    let mut previous = 0;
    for (offset, matched) in src.match_indices(&needle) {
        output.push_str(&src[previous..offset]);
        origin.extend((previous..offset).map(|i| runtime.source_offset(base + i)));
        output.push_str(&replacement);
        origin.extend(std::iter::repeat_n(
            runtime.source_offset(base + offset),
            replacement.len(),
        ));
        previous = offset + matched.len();
    }
    output.push_str(&src[previous..]);
    // Include the final byte boundary for missing-token and end-of-range diagnostics.
    origin.extend((previous..=src.len()).map(|i| runtime.source_offset(base + i)));
    Ok((output, origin))
}

fn expand_bound(value: &Value) -> Result<i32, EvalError> {
    match value.m1_scalar()? {
        crate::value::M1Scalar::Integer(value) => Ok(value),
        crate::value::M1Scalar::UnsignedInteger(value) => {
            i32::try_from(value).map_err(|_| EvalError::TypeError {
                detail: format!("expand bound {value} is outside the M1 Integer range"),
            })
        }
        other => Err(EvalError::TypeError {
            detail: format!("expand bound must be integral, got {other:?}"),
        }),
    }
}

/// Execute a `local` / `static local` declaration. The `name` field is the
/// variable; the optional `value` field its initialiser. A `static` keyword (a
/// `Static` child) makes it persist across function entry/exit, keyed by the
/// owning function symbol — and it is only initialised once (its persisted value
/// survives re-execution). A plain `local` is (re)initialised each time.
fn exec_local_declaration(
    node: &Node,
    ctx: &mut EvalCtx,
    runtime: &mut EvalRuntime<'_>,
) -> Result<(), EvalError> {
    let name_node = node
        .child_by_field(Field::Name)
        .ok_or_else(|| shape_err(node, "local declaration name"))?;
    let var = name_node.text().trim().to_string();

    let is_static = node.children().iter().any(|c| c.kind() == Kind::Static);

    // The declared type annotation, if any, drives coercion of the initialiser so
    // `local <Float> x = 1;` stores a Float, not an Integer (the annotation is
    // authoritative per the manual).
    let declared = node
        .child_by_field(Field::TypeAnnotation)
        .and_then(|a| a.child_by_field(Field::Type))
        .and_then(|t| declared_local_type(t.text()));

    if is_static {
        // A static local initialises exactly once: its persisted slot survives
        // every later tick, so do not re-run the initialiser if it already holds a
        // value. Keyed by the owning function symbol so two functions' statics do
        // not collide.
        let fn_symbol = ctx
            .fn_symbol
            .ok_or_else(|| EvalError::UnsupportedConstruct {
                kind: "static local outside a function".to_string(),
                at: node.byte_range().start,
            })?;
        if ctx.env.get_static(fn_symbol, &var).is_none() {
            let init = match node.child_by_field(Field::Value) {
                Some(v) => coerce_to(eval_with_runtime(&v, ctx, runtime)?, declared, ctx, &var)?,
                None => default_for(declared),
            };
            let fn_symbol = ctx.fn_symbol.unwrap().to_string();
            ctx.env.set_static(&fn_symbol, &var, init);
        }
        return Ok(());
    }

    // A plain local is (re)initialised on every execution.
    let value = match node.child_by_field(Field::Value) {
        Some(v) => coerce_to(eval_with_runtime(&v, ctx, runtime)?, declared, ctx, &var)?,
        None => default_for(declared),
    };
    ctx.env.set_local(var, value);
    Ok(())
}

/// Coerce an initialiser value to a declared local type. Only the numeric
/// widenings the language allows are applied (an integer literal initialising a
/// `<Float>` local becomes a float); a genuinely incompatible value is left as-is
/// rather than guessed — the type checker is the authority on validity, and the
/// evaluator does not silently change a value's meaning.
fn coerce_to(
    value: Value,
    declared: Option<ValueType>,
    ctx: &EvalCtx,
    local: &str,
) -> Result<Value, EvalError> {
    let Some(ty) = declared else {
        return Ok(value);
    };
    expr::coerce_for_declared_type(local, value, ty, ctx.project)
}

/// The default value for an uninitialised typed local. M1 requires initialisers
/// in practice, but a bare `local x;` with a known type gets a zero of that type
/// so a later read does not fail loud spuriously; an untyped bare local defaults
/// to integer zero.
fn default_for(declared: Option<ValueType>) -> Value {
    match declared {
        Some(ValueType::Float) => Value::m1_float(0.0),
        Some(ValueType::Unsigned) => Value::m1_unsigned(0),
        Some(ValueType::Boolean) => Value::Bool(false),
        Some(ValueType::String) => Value::Str(String::new()),
        _ => Value::m1_integer(0),
    }
}

/// A fail-loud shape error for a malformed statement node.
fn shape_err(node: &Node, what: &str) -> EvalError {
    EvalError::UnsupportedConstruct {
        kind: format!("malformed {what}"),
        at: node.byte_range().start,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::calib::Calibration;
    use crate::env::{Env, StateStore};
    use crate::trace::Trace;
    use m1_core::parse;
    use m1_typecheck::Project;
    use std::path::Path;

    fn mini_project() -> Project {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mini");
        crate::loader::load(&dir.join("Project.m1prj"), None)
            .expect("mini fixture loads")
            .project
    }

    struct Harness {
        project: Project,
        calib: Calibration,
        env: Env,
        state: StateStore,
        trace: Trace,
    }

    impl Harness {
        fn new() -> Harness {
            Harness {
                project: mini_project(),
                calib: Calibration::default(),
                env: Env::new(),
                state: StateStore::new(),
                trace: Trace::new(),
            }
        }

        fn ctx(&mut self) -> EvalCtx<'_> {
            EvalCtx {
                project: &self.project,
                calib: &self.calib,
                env: &mut self.env,
                state: &mut self.state,
                group: Some("Root.Demo"),
                fn_symbol: Some("Root.Demo.Update"),
                script_name: "Demo.Update.m1scr",
                dt: 0.01,
                scripts: &[],
                signature_m1_types: None,
                object_rules: None,
                depth: 0,
                trace: Some(&mut self.trace),
            }
        }

        /// Parse `src` and execute every top-level statement against this harness.
        fn run(&mut self, src: &str) -> Result<(), EvalError> {
            let cst = parse(src);
            let root = cst.root();
            let mut ctx = self.ctx();
            for child in root.children() {
                if is_statement(child.kind()) {
                    exec(&child, &mut ctx)?;
                }
            }
            Ok(())
        }
    }

    // ---- Task 20: assignment + expression statement ----

    #[test]
    fn plain_assignment_writes_channel() {
        let mut h = Harness::new();
        h.run("Output = 42.0;\n").unwrap();
        assert_eq!(h.env.get("Root.Demo.Output"), Some(&Value::m1_float(42.0)));
        // The channel write is also recorded in the trace.
        assert_eq!(
            h.trace.channels.get("Root.Demo.Output"),
            Some(&vec![Value::m1_float(42.0)])
        );
    }

    #[test]
    fn assignment_evaluates_rhs_expression() {
        let mut h = Harness::new();
        h.env.set("Root.Demo.Speed", Value::m1_float(10.0));
        h.calib.params.insert(
            "Demo.Gain".to_string(),
            crate::value::M1Scalar::FloatingPoint(2.5),
        );
        h.run("Output = Speed * Gain;\n").unwrap();
        assert_eq!(h.env.get("Root.Demo.Output"), Some(&Value::m1_float(25.0)));
    }

    #[test]
    fn this_target_writes_group_channel() {
        let mut h = Harness::new();
        h.run("This.Output = 7.0;\n").unwrap();
        assert_eq!(h.env.get("Root.Demo.Output"), Some(&Value::m1_float(7.0)));
    }

    #[test]
    fn assignment_to_local_writes_local() {
        let mut h = Harness::new();
        // A local must be declared first to be a known local name.
        h.run("local acc = 1;\nacc = 5;\n").unwrap();
        assert_eq!(h.env.get_local("acc"), Some(&Value::m1_integer(5)));
        // It is NOT mistaken for a project channel write.
        assert!(!h.trace.channels.contains_key("Root.Demo.acc"));
    }

    #[test]
    fn compound_add_reads_then_writes() {
        let mut h = Harness::new();
        h.env.set("Root.Demo.Output", Value::m1_integer(10));
        h.run("Output += 5;\n").unwrap();
        assert_eq!(h.env.get("Root.Demo.Output"), Some(&Value::m1_float(15.0)));
    }

    #[test]
    fn compound_on_local() {
        let mut h = Harness::new();
        h.run("local n = 3;\nn *= 4;\n").unwrap();
        assert_eq!(h.env.get_local("n"), Some(&Value::m1_integer(12)));
    }

    #[test]
    fn compound_on_unset_channel_fails_loud() {
        let mut h = Harness::new();
        // `Output += 1` with no current value cannot read-then-write.
        match h.run("Output += 1;\n") {
            Err(EvalError::MissingInput { .. }) => {}
            other => panic!("expected MissingInput, got {other:?}"),
        }
    }

    #[test]
    fn out_assignment_writes_the_out_slot() {
        let mut h = Harness::new();
        // `Out = <expr>;` is the user-function return assignment: it writes the
        // env out-slot, not a project channel (and does not fail loud as an
        // unresolved target the way it did before P15-D).
        h.run("Out = 3 * 2;\n").unwrap();
        assert_eq!(h.env.get_out(), Some(&Value::m1_integer(6)));
        // It is NOT recorded as a project channel write.
        assert!(!h.trace.channels.contains_key("Out"));
        assert!(!h.trace.channels.contains_key("Root.Demo.Out"));
    }

    #[test]
    fn out_compound_assignment_reads_then_writes_the_out_slot() {
        let mut h = Harness::new();
        // A compound `Out +=` reads the current out-slot first, then writes back.
        h.run("Out = 1;\nOut += 4;\n").unwrap();
        assert_eq!(h.env.get_out(), Some(&Value::m1_integer(5)));
    }

    #[test]
    fn unresolved_target_fails_loud() {
        let mut h = Harness::new();
        match h.run("NoSuchChannel = 1;\n") {
            Err(EvalError::UnresolvedSymbol { name }) => assert_eq!(name, "NoSuchChannel"),
            other => panic!("expected UnresolvedSymbol, got {other:?}"),
        }
    }

    #[test]
    fn expression_statement_runs_for_side_effects() {
        let mut h = Harness::new();
        // A System.* IO call is a documented stub; as an expression statement it
        // evaluates (for its side effect / value) and is discarded without error.
        h.run("System.Reset();\n")
            .expect_err("Reset is not stubbed -> fail loud");
        // A stubbed System.TickPeriod() call as a statement does not error.
        h.run("System.TickPeriod();\n")
            .expect("TickPeriod is a documented stub");
    }

    #[test]
    fn qualified_builtin_call_is_not_shadowed_by_same_named_local() {
        let mut h = Harness::new();
        h.run("local Calculate = 0;\nOutput = Calculate.Max(1, 2);\n")
            .expect("the complete builtin callee resolves before its receiver");

        assert_eq!(h.env.get("Root.Demo.Output"), Some(&Value::m1_float(2.0)));
    }

    // ---- Task 21: if/else ----

    #[test]
    fn if_true_runs_consequence() {
        let mut h = Harness::new();
        h.run("if (true)\n{\n\tOutput = 1.0;\n}\n").unwrap();
        assert_eq!(h.env.get("Root.Demo.Output"), Some(&Value::m1_float(1.0)));
    }

    #[test]
    fn if_false_skips_consequence() {
        let mut h = Harness::new();
        h.run("if (false)\n{\n\tOutput = 1.0;\n}\n").unwrap();
        assert_eq!(h.env.get("Root.Demo.Output"), None);
    }

    #[test]
    fn if_else_runs_alternative() {
        let mut h = Harness::new();
        h.run("if (false)\n{\n\tOutput = 1.0;\n}\nelse\n{\n\tOutput = 2.0;\n}\n")
            .unwrap();
        assert_eq!(h.env.get("Root.Demo.Output"), Some(&Value::m1_float(2.0)));
    }

    #[test]
    fn else_if_chain_picks_middle() {
        let mut h = Harness::new();
        h.env.set("Root.Demo.Speed", Value::m1_float(5.0));
        h.run(
            "if (Speed > 10.0)\n{\n\tOutput = 1.0;\n}\nelse if (Speed > 3.0)\n{\n\tOutput = 2.0;\n}\nelse\n{\n\tOutput = 3.0;\n}\n",
        )
        .unwrap();
        assert_eq!(h.env.get("Root.Demo.Output"), Some(&Value::m1_float(2.0)));
    }

    #[test]
    fn if_non_bool_condition_fails_loud() {
        let mut h = Harness::new();
        match h.run("if (1)\n{\n\tOutput = 1.0;\n}\n") {
            Err(EvalError::TypeError { .. }) => {}
            other => panic!("expected TypeError, got {other:?}"),
        }
    }

    // ---- Task 21: when/is ----

    #[test]
    fn when_matches_enum_member() {
        let mut h = Harness::new();
        // Seed the subject as an enum value; the matching is-clause runs.
        h.env.set(
            "Root.Demo.Speed",
            Value::Enum {
                id: 1,
                member: "On".to_string(),
            },
        );
        h.run("when (Speed)\n{\n\tis (On)\n\t{\n\t\tOutput = 1.0;\n\t}\n\tis (Off)\n\t{\n\t\tOutput = 2.0;\n\t}\n}\n")
            .unwrap();
        assert_eq!(h.env.get("Root.Demo.Output"), Some(&Value::m1_float(1.0)));
    }

    #[test]
    fn when_matches_qualified_member() {
        let mut h = Harness::new();
        h.env.set(
            "Root.Demo.Speed",
            Value::Enum {
                id: 1,
                member: "Off".to_string(),
            },
        );
        // `is (State.Off)` matches by the trailing member segment.
        h.run("when (Speed)\n{\n\tis (State.On)\n\t{\n\t\tOutput = 1.0;\n\t}\n\tis (State.Off)\n\t{\n\t\tOutput = 2.0;\n\t}\n}\n")
            .unwrap();
        assert_eq!(h.env.get("Root.Demo.Output"), Some(&Value::m1_float(2.0)));
    }

    #[test]
    fn when_pattern_list_matches_any() {
        let mut h = Harness::new();
        h.env.set(
            "Root.Demo.Speed",
            Value::Enum {
                id: 1,
                member: "B".to_string(),
            },
        );
        h.run("when (Speed)\n{\n\tis (A or B)\n\t{\n\t\tOutput = 9.0;\n\t}\n\tis (C)\n\t{\n\t\tOutput = 1.0;\n\t}\n}\n")
            .unwrap();
        assert_eq!(h.env.get("Root.Demo.Output"), Some(&Value::m1_float(9.0)));
    }

    #[test]
    fn when_no_match_runs_nothing() {
        let mut h = Harness::new();
        h.env.set(
            "Root.Demo.Speed",
            Value::Enum {
                id: 1,
                member: "Z".to_string(),
            },
        );
        h.run("when (Speed)\n{\n\tis (A)\n\t{\n\t\tOutput = 1.0;\n\t}\n}\n")
            .unwrap();
        assert_eq!(h.env.get("Root.Demo.Output"), None);
    }

    // ---- Task 21: expand/to ----

    #[test]
    fn expand_loop_binds_interpolation() {
        let mut h = Harness::new();
        // Expand writes to locals named Out1..Out3, each set to its index.
        h.run("expand (i = 1 to 3)\n{\n\tlocal Out$(i) = i;\n}\n")
            .unwrap();
        assert_eq!(h.env.get_local("Out1"), Some(&Value::m1_integer(1)));
        assert_eq!(h.env.get_local("Out2"), Some(&Value::m1_integer(2)));
        assert_eq!(h.env.get_local("Out3"), Some(&Value::m1_integer(3)));
    }

    #[test]
    fn expand_accumulates_into_static() {
        let mut h = Harness::new();
        // Sum 1+2+3 = 6 into a static accumulator.
        h.run("static local total = 0;\nexpand (i = 1 to 3)\n{\n\ttotal += i;\n}\n")
            .unwrap();
        assert_eq!(
            h.env.get_static("Root.Demo.Update", "total"),
            Some(&Value::m1_integer(6))
        );
    }

    #[test]
    fn expanded_calls_keep_distinct_original_source_sites() {
        let src = "expand (i = 1 to 1) {\n Output = Integral.Normal(1.0, -1000.0, 1000.0, false, 0.0);\n}\nexpand (j = 1 to 1) {\n Speed  = Integral.Normal(1.0, -1000.0, 1000.0, false, 0.0);\n}";
        let cst = parse(src);
        let expected: Vec<_> = cst
            .root()
            .descendants()
            .filter(|n| n.kind() == Kind::CallExpression)
            .map(|n| ("Demo.Update.m1scr".to_string(), n.byte_range().start))
            .collect();
        let mut h = Harness::new();
        for tick in 0..3 {
            h.trace.push_tick(tick as f64 * 0.01);
            h.run(src).unwrap();
            assert_eq!(h.env.get("Root.Demo.Output"), h.env.get("Root.Demo.Speed"));
        }
        assert_eq!(h.trace.exprs.keys().cloned().collect::<Vec<_>>(), expected);
    }

    // ---- Task 21: local / static local ----

    #[test]
    fn expand_restores_loop_local_on_error() {
        let mut h = Harness::new();
        h.env.set_local("i", Value::m1_integer(99));
        assert!(h.run("expand (i = 1 to 1) { Output = Missing; }").is_err());
        assert_eq!(h.env.get_local("i"), Some(&Value::m1_integer(99)));
    }

    #[test]
    fn expansion_budgets_cover_siblings_nested_loops_and_cleanup() {
        for source in [
            "expand (i = 1 to 2) {} expand (j = 1 to 2) {}",
            "expand (i = 1 to 2) { expand (j = 1 to 1) {} }",
        ] {
            for (limit, succeeds) in [(3, false), (4, true)] {
                let mut h = Harness::new();
                h.env.set_local("i", Value::m1_integer(99));
                h.env.set_local("j", Value::m1_integer(88));
                let mut runtime = EvalRuntime::from_public(0.01);
                runtime.budget.as_mut().iterations_left = limit;
                let cst = parse(source);
                let result = exec_script_with_runtime(&cst.root(), &mut h.ctx(), &mut runtime);
                assert_eq!(result.is_ok(), succeeds, "{source}: {result:?}");
                if let Err(error) = result {
                    assert!(error.to_string().contains("iteration budget"));
                }
                assert_eq!(h.env.get_local("i"), Some(&Value::m1_integer(99)));
                assert_eq!(h.env.get_local("j"), Some(&Value::m1_integer(88)));
                assert!(runtime.source_origin.is_none());
            }
        }
    }

    #[test]
    fn expansion_source_bytes_are_charged_before_allocating_or_executing() {
        let source = "expand (i = 9 to 10) { local X$(i) = i; }";
        let total = "{ local X9 = i; }".len() + "{ local X10 = i; }".len();
        for (limit, succeeds) in [(total - 1, false), (total, true)] {
            let mut h = Harness::new();
            let mut runtime = EvalRuntime::from_public(0.01);
            runtime.budget.as_mut().bytes_left = limit;
            let cst = parse(source);
            let result = exec_script_with_runtime(&cst.root(), &mut h.ctx(), &mut runtime);
            assert_eq!(result.is_ok(), succeeds);
            if let Err(error) = result {
                assert!(error.to_string().contains("generated-source budget"));
            }
            assert_eq!(h.env.get_local("X9"), Some(&Value::m1_integer(9)));
            assert_eq!(h.env.get_local("X10").is_some(), succeeds);
            assert!(h.env.get_local("i").is_none());
            assert!(runtime.source_origin.is_none());
        }
    }

    #[test]
    fn expanded_nested_calls_keep_byte_offsets_after_substitution() {
        for (start, end) in [(9, 10), (10, 9), (2147483647, 2147483647)] {
            let source = format!(
                "// é🚘\nexpand (i = {start} to {end}) {{ local X$(i) = i; expand (j = 1 to 1) {{ Output = System.Ticks(); }} }}"
            );
            let cst = parse(&source);
            let call = cst
                .root()
                .descendants()
                .find(|n| n.kind() == Kind::CallExpression)
                .unwrap();
            let site = crate::CallSite::of("Demo.Update.m1scr", &call);
            let mut h = Harness::new();
            h.env
                .set_io_override("System.Ticks", Value::m1_unsigned(99));
            h.env
                .set_io_override_at("System.Ticks", site.clone(), Value::m1_unsigned(42));
            h.trace.push_tick(0.0);
            h.run(&source).unwrap();
            assert_eq!(h.env.get("Root.Demo.Output"), Some(&Value::m1_float(42.0)));
            assert_eq!(
                h.trace.exprs.keys().cloned().collect::<Vec<_>>(),
                vec![(site.0.clone(), site.1)]
            );
            assert!(h.trace.hardware.iter().all(|record| record.site == site
                && record.source == crate::HardwareValueSource::ScenarioExact));
        }
    }

    #[test]
    fn expanded_syntax_error_maps_to_original_source_and_restores_state() {
        let source = "// é\nexpand (i = -1 to -1) { local X$(i) = 1; }";
        let cst = parse(source);
        assert!(cst.syntax_diagnostics().is_empty());
        let mut h = Harness::new();
        h.env.set_local("i", Value::m1_integer(99));
        let mut runtime = EvalRuntime::from_public(0.01);
        let error = exec_script_with_runtime(&cst.root(), &mut h.ctx(), &mut runtime).unwrap_err();
        let EvalError::UnsupportedConstruct { at, kind } = error else {
            panic!("{error:?}")
        };
        assert!(kind.contains("syntax error"));
        assert!(
            at >= source.find('{').unwrap() && at <= source.len(),
            "{at}: {kind}"
        );
        assert!(runtime.source_origin.is_none());
        assert_eq!(h.env.get_local("i"), Some(&Value::m1_integer(99)));
    }

    #[test]
    fn local_declaration_initialises() {
        let mut h = Harness::new();
        h.run("local scaled = 3 * 4;\n").unwrap();
        assert_eq!(h.env.get_local("scaled"), Some(&Value::m1_integer(12)));
    }

    #[test]
    fn typed_local_coerces_initialiser() {
        let mut h = Harness::new();
        h.run(
            "local <Float> x = 1;\n\
             local <Integer> signed = 4294967295u;\n\
             local <Unsigned Integer> unsigned = -1;\n",
        )
        .unwrap();
        assert_eq!(h.env.get_local("x"), Some(&Value::m1_float(1.0)));
        assert_eq!(h.env.get_local("signed"), Some(&Value::m1_integer(-1)));
        assert_eq!(
            h.env.get_local("unsigned"),
            Some(&Value::m1_unsigned(u32::MAX))
        );

        h.run("x = 2;\nsigned = 1u;\nunsigned = -2;\n").unwrap();
        assert_eq!(h.env.get_local("x"), Some(&Value::m1_float(2.0)));
        assert_eq!(h.env.get_local("signed"), Some(&Value::m1_integer(1)));
        assert_eq!(
            h.env.get_local("unsigned"),
            Some(&Value::m1_unsigned(u32::MAX - 1))
        );
    }

    #[test]
    fn static_local_accumulates_and_reads_back() {
        let mut h = Harness::new();
        // A canonical stateful pattern: a static accumulator updated and then read
        // back into a channel. The static read must resolve to its persisted slot,
        // not fail loud as unresolved.
        h.run("static local accum = 0.0;\naccum += 2.5;\nOutput = accum;\n")
            .unwrap();
        assert_eq!(
            h.env.get_static("Root.Demo.Update", "accum"),
            Some(&Value::m1_float(2.5))
        );
        assert_eq!(h.env.get("Root.Demo.Output"), Some(&Value::m1_float(2.5)));
    }

    #[test]
    fn static_local_initialises_once_and_persists() {
        let mut h = Harness::new();
        // First declaration seeds the static to 0; a later write changes it; a
        // second declaration (re-execution) does NOT reset it.
        h.run("static local accum = 0.0;\naccum = 10.0;\n").unwrap();
        assert_eq!(
            h.env.get_static("Root.Demo.Update", "accum"),
            Some(&Value::m1_float(10.0))
        );
        // Re-running the declaration keeps the persisted value.
        h.run("static local accum = 0.0;\n").unwrap();
        assert_eq!(
            h.env.get_static("Root.Demo.Update", "accum"),
            Some(&Value::m1_float(10.0))
        );
    }

    // ---- Task 21: block ----

    #[test]
    fn block_runs_children_in_order() {
        let mut h = Harness::new();
        h.run("{\n\tlocal a = 1;\n\tlocal b = 2;\n\tOutput = 3.0;\n}\n")
            .unwrap();
        assert_eq!(h.env.get_local("a"), Some(&Value::m1_integer(1)));
        assert_eq!(h.env.get_local("b"), Some(&Value::m1_integer(2)));
        assert_eq!(h.env.get("Root.Demo.Output"), Some(&Value::m1_float(3.0)));
    }

    #[test]
    fn empty_statement_is_noop() {
        let mut h = Harness::new();
        h.run(";\n").unwrap();
    }

    // ---- Task 22: whole-script execution ----

    #[test]
    fn recovered_syntax_rejected_before_direct_execution() {
        for source in [
            "Output = 1.0; @@@",
            "Output = 1.0; if (false) { @@@ }",
            "Output = 1.0; local <Integer> = 1;",
            "Output = 1.0",
        ] {
            for entry in 0..4 {
                let source = if entry < 2 {
                    source.to_string()
                } else {
                    format!("{{ {source} }}")
                };
                let cst = parse(&source);
                assert!(!cst.syntax_diagnostics().is_empty());
                let root = cst.root();
                let mut h = Harness::new();
                h.env.set("Root.Demo.Output", Value::m1_float(7.0));
                let result = match entry {
                    0 => exec_script(&root, &mut h.ctx()),
                    1 => exec_script_at_time(&root, &mut h.ctx(), crate::EvalTime::at_start(0.01)),
                    _ => {
                        let block = root
                            .child_nodes()
                            .find(|n| n.kind() == Kind::Block)
                            .unwrap();
                        if entry == 2 {
                            exec(&block, &mut h.ctx())
                        } else {
                            exec_at_time(&block, &mut h.ctx(), crate::EvalTime::at_start(0.01))
                        }
                    }
                };
                let error = result
                    .expect_err("recovered syntax must not execute")
                    .to_string();
                assert!(
                    error.contains("syntax error") && error.contains("Demo.Update.m1scr"),
                    "{error}"
                );
                assert_eq!(h.env.get("Root.Demo.Output"), Some(&Value::m1_float(7.0)));
            }
        }
    }

    #[test]
    fn recovered_syntax_rejected_before_startup_calls() {
        struct NoCalls;
        impl crate::HardwareAdapter for NoCalls {
            fn call(&mut self, _: &crate::HardwareCall) -> Result<crate::AdapterReply, EvalError> {
                panic!("syntax must be checked before a hardware call")
            }
        }
        let cst = parse("System.Ticks(); @@@");
        let mut h = Harness::new();
        let mut adapter = NoCalls;
        let mut runtime = EvalRuntime {
            time: crate::EvalTime::startup(0.01),
            hardware: Some(&mut adapter),
            serial: crate::expr::SerialRuntime::fresh(),
            can: crate::expr::CanRuntime::fresh(),
            budget: crate::budget::Budget::default(),
            source_origin: None,
            evaluation_depth: 0,
        };
        assert!(exec_script_with_runtime(&cst.root(), &mut h.ctx(), &mut runtime).is_err());
    }

    #[test]
    fn recovered_syntax_rejected_in_expanded_root() {
        let cst = parse("{ Output = 1.0; @@@ }");
        let mut h = Harness::new();
        let mut runtime = EvalRuntime::from_public(0.01);
        assert!(exec_expanded_root(&cst.root(), &mut h.ctx(), &mut runtime).is_err());
        assert_eq!(h.env.get("Root.Demo.Output"), None);
    }

    #[test]
    fn syntax_preflight_accepts_comments_blocks_and_empty_statements() {
        let cst = parse("// comment\n; { /* comment */ Output = 1.0; ; } ;");
        let mut h = Harness::new();
        exec_script(&cst.root(), &mut h.ctx()).unwrap();
        assert_eq!(h.env.get("Root.Demo.Output"), Some(&Value::m1_float(1.0)));
    }

    #[test]
    fn exec_script_runs_the_fixture_end_to_end() {
        // The mini fixture's Demo.Update.m1scr:
        //   local scaled = Speed * Gain;
        //   Output = scaled;
        // Seed Speed and Gain; running the whole script writes Output.
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mini");
        let loaded = crate::loader::load(
            &dir.join("Project.m1prj"),
            Some(&dir.join("parameters.m1cfg")),
        )
        .expect("mini fixture loads");

        let mut env = Env::new();
        env.set("Root.Demo.Speed", Value::m1_float(20.0));
        let mut state = StateStore::new();
        let mut trace = Trace::new();
        trace.push_tick(0.0);

        let script = &loaded.scripts[0];
        let root = script.cst.root();
        let mut ctx = EvalCtx {
            project: &loaded.project,
            calib: &loaded.calib,
            env: &mut env,
            state: &mut state,
            group: Some("Root.Demo"),
            fn_symbol: Some("Root.Demo.Update"),
            script_name: &script.name,
            dt: 0.01,
            scripts: &[],
            signature_m1_types: Some(&loaded.signature_m1_types),
            object_rules: Some(&loaded.object_rules),
            depth: 0,
            trace: Some(&mut trace),
        };

        exec_script(&root, &mut ctx).expect("script executes");

        // Gain is 2.5 (from parameters.m1cfg, written as Demo.Gain); Speed is 20,
        // so Output = 20 * 2.5 = 50.
        assert_eq!(env.get("Root.Demo.Output"), Some(&Value::m1_float(50.0)));
        // And the output write landed in the trace's channel column.
        assert_eq!(
            trace.channels.get("Root.Demo.Output"),
            Some(&vec![Value::m1_float(50.0)])
        );
    }
}
