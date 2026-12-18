use super::{ParseErrorKind, CEL_ENV};
use cel::common::ast::operators;
use cel::common::ast::{CallExpr, EntryExpr, Expr, IdedEntryExpr, IdedExpr, LiteralValue};

pub(super) fn resolves_to_boolean(expr: &IdedExpr) -> bool {
    match &expr.expr {
        Expr::Literal(LiteralValue::Boolean(_)) => true,
        Expr::Literal(_) => false,
        Expr::List(_) | Expr::Map(_) | Expr::Struct(_) => false,
        Expr::Call(call) => match call.func_name.as_str() {
            operators::LOGICAL_AND
            | operators::LOGICAL_OR
            | operators::LOGICAL_NOT
            | operators::EQUALS
            | operators::NOT_EQUALS
            | operators::GREATER
            | operators::LESS
            | operators::GREATER_EQUALS
            | operators::LESS_EQUALS
            | operators::IN => true,
            operators::ADD
            | operators::SUBSTRACT
            | operators::MULTIPLY
            | operators::DIVIDE
            | operators::MODULO
            | operators::NEGATE => false,
            operators::CONDITIONAL => call.args.iter().skip(1).all(resolves_to_boolean),
            _ => true,
        },
        Expr::Comprehension(comprehension) => match &comprehension.result {
            IdedExpr {
                expr: Expr::Ident(name),
                ..
            } if *name == comprehension.accu_var => resolves_to_boolean(&comprehension.accu_init),
            result => resolves_to_boolean(result),
        },
        Expr::Ident(_) | Expr::Select(_) => true,
        Expr::Unspecified => false,
    }
}

pub(super) fn unknown_reference(expr: &IdedExpr) -> Option<ParseErrorKind> {
    match &expr.expr {
        Expr::Call(call) => unknown_call(call)
            .or_else(|| call.target.as_deref().and_then(unknown_reference))
            .or_else(|| call.args.iter().find_map(unknown_reference)),
        Expr::Select(select) => unknown_reference(&select.operand),
        Expr::List(list) => list.elements.iter().find_map(unknown_reference),
        Expr::Map(map) => map.entries.iter().find_map(unknown_entry),
        Expr::Struct(structure) => unknown_type(&structure.type_name)
            .or_else(|| structure.entries.iter().find_map(unknown_entry)),
        Expr::Comprehension(comprehension) => [
            &comprehension.iter_range,
            &comprehension.accu_init,
            &comprehension.loop_cond,
            &comprehension.loop_step,
            &comprehension.result,
        ]
        .into_iter()
        .find_map(unknown_reference),
        Expr::Ident(_) | Expr::Literal(_) | Expr::Unspecified => None,
    }
}

fn unknown_entry(entry: &IdedEntryExpr) -> Option<ParseErrorKind> {
    match &entry.expr {
        EntryExpr::StructField(field) => unknown_reference(&field.value),
        EntryExpr::MapEntry(entry) => {
            unknown_reference(&entry.key).or_else(|| unknown_reference(&entry.value))
        }
    }
}

fn unknown_type(name: &str) -> Option<ParseErrorKind> {
    let name = name.strip_prefix('.').unwrap_or(name);
    CEL_ENV
        .types()
        .find_struct(name)
        .is_none()
        .then(|| ParseErrorKind::UnknownType(name.to_owned()))
}

fn unknown_call(call: &CallExpr) -> Option<ParseErrorKind> {
    let name = call.func_name.as_str();
    // Don't check expanded macros, such as `_==_`, `@in`, `_[_]`
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.'))
    {
        return None;
    }
    let known = call
        .target
        .as_deref()
        .and_then(qualified_name)
        .is_some_and(|target| provides(&format!("{target}.{name}"), false))
        || provides(name, call.target.is_some());

    (!known).then(|| ParseErrorKind::UnknownFunction(name.to_owned()))
}

fn qualified_name(expr: &IdedExpr) -> Option<String> {
    match &expr.expr {
        Expr::Ident(name) => Some(name.clone()),
        Expr::Select(select) if !select.test => {
            qualified_name(&select.operand).map(|operand| format!("{operand}.{}", select.field))
        }
        _ => None,
    }
}

fn provides(name: &str, method: bool) -> bool {
    let name = name.strip_prefix('.').unwrap_or(name);
    CEL_ENV.function(name).is_some_and(|function| {
        function
            .overloads()
            .any(|overload| overload.is_member_function() == method)
    })
}

#[cfg(test)]
mod tests {
    use crate::limit::cel::{Expression, ParseErrorKind, Predicate};

    #[test]
    fn conditions_that_cannot_resolve_to_a_bool_are_rejected() {
        for source in [
            "42",
            "'42'",
            "null",
            "[42]",
            "{'a': 1}",
            "1 + 2",
            "a - 1",
            "2 * 3",
            "6 / 3",
            "7 % 2",
            "-a",
            "a ? true : 2",
            "a ? 1 : false",
            "[1].map(x, x)",
            "['a'].filter(x, x.startsWith('a'))",
        ] {
            let err = Predicate::parse(source).expect_err("not a condition");
            assert!(
                matches!(err.kind(), ParseErrorKind::NotABoolean),
                "{source}: {err}"
            );
        }
    }

    #[test]
    fn valid_conditions_are_accepted() {
        for source in [
            "true",
            "a",
            "a.b",
            "has(a.b)",
            "a[0]",
            "a.startsWith('b')",
            "a && b || !c",
            "a && b",
            "!a",
            "a == 42",
            "b != 42",
            "c > 1",
            "d < 1",
            "e >= 1",
            "f <= 1",
            "g in [1]",
            "h ? true : false",
            "[1].all(x, x > 0)",
            "[1].exists(x, x > 0)",
            "[1].exists_one(x, x > 0)",
            "[1].map(x, x)[0] == 1",
        ] {
            Predicate::parse(source).unwrap_or_else(|err| panic!("{source}: {err}"));
        }
    }

    #[test]
    fn expressions_calling_unknown_functions_are_rejected() {
        for source in [
            "unknown_fn(a)",
            "a.nope()",
            "trim(a)",
            "fn342(a)",
            "a == unknown_fn(b)",
            "[a, unknown_fn(b)]",
            "{'k': 1, 'v': unknown_fn(a)}",
            "[1].all(x, x.n())",
            "unknown_fn(a).all(x, x)",
            "a.optMap(u, unknown_fn(u))",
            "[1].all(x)",
            "[1].exists(x, y, x > y)",
            "[1].map(x)",
            "map([1], x, x)",
            "has(a, b)",
            "a.optMap(x)",
            "[1].sortBy(x)",
        ] {
            let err = Expression::parse(source).expect_err("calls an unknown function");
            assert!(
                matches!(err.kind(), ParseErrorKind::UnknownFunction(_)),
                "{source}: {err}"
            );
        }
    }

    #[test]
    fn valid_expressions_are_accepted() {
        for source in [
            "int(a)",
            "size([a])",
            "'a'.trim()",
            "strings.quote(a)",
            "[1].all(x, x > 0)",
            "descriptors[0].?user.optMap(u, u.lowerAscii()).orValue('anonymous')",
            ".strings.quote(a)",
        ] {
            Expression::parse(source).unwrap_or_else(|err| panic!("{source}: {err}"));
        }
    }

    #[test]
    fn expressions_constructing_unknown_types_are_rejected() {
        for source in [
            "UnknownType{a: 1}",
            ".Foo{a: 1}",
            "a.b.Foo{}",
            "[Bar{}]",
            "{'k': UnknownType{}}",
            "Type_32{a: 1} == a",
        ] {
            let err = Expression::parse(source).expect_err("constructs an unknown type");
            assert!(
                matches!(err.kind(), ParseErrorKind::UnknownType(_)),
                "{source}: {err}"
            );
        }
    }
}
