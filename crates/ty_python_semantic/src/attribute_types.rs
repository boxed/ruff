//! Support for the `attribute-types` analysis option: a per-class mapping
//! that declares the type of an attribute the class's own source or stubs
//! don't give — one a framework installs at runtime, one the project
//! configures (Django's `request.user` is whatever `AUTH_USER_MODEL` names),
//! or one added by an explicit patch.
//!
//! Configured in `pyproject.toml` (or `ty.toml`) under
//! `[tool.ty.analysis.attribute-types]`, as a table whose keys are
//! dotted paths of the form `module.Class.attr` and whose values are type
//! expressions for the attribute — a dotted path to a class (its instance
//! type is used) or a `Callable[[...], ...]`. The mapping is attached to
//! [`crate::AnalysisSettings`] and consulted by `infer_attribute_load` when
//! the receiver is an instance of the named class (or a subclass), or the
//! class object itself.

use rustc_hash::FxHashMap;

use ruff_python_ast as ast;
use ruff_python_parser::parse_expression;
use ty_module_resolver::{ImportingFile, ModuleName, resolve_module, resolve_module_confident};
use ty_python_core::ProgramFile;
use ty_python_core::program::Program;

use crate::place::{builtins_symbol, imported_symbol};
use crate::types::{Parameter, Parameters, Signature, Type};
use crate::{Db, ProgramEnvironment};

/// A parsed `attribute-types` mapping, indexed by attribute name for
/// O(1) lookup. The per-attribute list preserves the configuration order from
/// TOML so the first matching class wins deterministically.
#[derive(Debug, Default, Clone, PartialEq, Eq, get_size2::GetSize)]
pub struct AttributeTypesMap {
    by_attr: FxHashMap<String, Vec<AttributeTypeEntry>>,
}

#[derive(Debug, Clone, PartialEq, Eq, get_size2::GetSize)]
struct AttributeTypeEntry {
    /// Dotted path to the class on which the attribute lives (e.g.
    /// `django.http.HttpRequest` or, for builtins, `int`).
    class_path: String,
    /// Dotted path to the attribute's type (e.g. `mypkg.User` or `int`).
    type_path: String,
}

impl AttributeTypesMap {
    /// Build a map from an iterator of `(dotted_key, type_path)` pairs. Each
    /// dotted key has the form `module.Class.attr`; the last segment becomes
    /// the attribute name and the prefix becomes the class path. Entries with
    /// fewer than two segments are silently skipped because they cannot
    /// identify a class.
    pub fn from_entries<I, K, V>(iter: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: AsRef<str>,
        V: Into<String>,
    {
        let mut by_attr: FxHashMap<String, Vec<AttributeTypeEntry>> = FxHashMap::default();
        for (key, type_path) in iter {
            let key = key.as_ref();
            let Some((class_path, attr_name)) = key.rsplit_once('.') else {
                continue;
            };
            if class_path.is_empty() || attr_name.is_empty() {
                continue;
            }
            by_attr
                .entry(attr_name.to_owned())
                .or_default()
                .push(AttributeTypeEntry {
                    class_path: class_path.to_owned(),
                    type_path: type_path.into(),
                });
        }
        Self { by_attr }
    }

    pub fn is_empty(&self) -> bool {
        self.by_attr.is_empty()
    }
}

/// If an `attribute-types` entry applies to `receiver` for the given
/// `attr_name`, resolve it to the configured `Type`. Returns `None` if no
/// entry matches (either no class match, or the configured type path cannot
/// be resolved).
pub(crate) fn resolve_attribute_type<'db>(
    db: &'db dyn Db,
    file: ProgramFile<'db>,
    receiver: Type<'db>,
    attr_name: &str,
) -> Option<Type<'db>> {
    // Hold the borrow on `db.analysis_settings(file)` only long enough to
    // clone the candidate entries. Further db calls invalidate that borrow.
    let candidates: Vec<(String, String)> = {
        let entries = db
            .analysis_settings(file.file(db))
            .attribute_types
            .by_attr
            .get(attr_name)?;
        entries
            .iter()
            .map(|e| (e.class_path.clone(), e.type_path.clone()))
            .collect()
    };

    for (class_path, type_path) in candidates {
        let Some(class_instance) = resolve_dotted_instance(db, Modules::File(file), &class_path)
        else {
            continue;
        };
        // Match when the receiver is an instance of the configured class (or a
        // subclass) *or* when it is the class object itself (`type[Class]`), so
        // that an attribute set directly on the class — e.g.
        // `AnonymousUser.is_work_leader = lambda self: False` — is also accepted.
        let env = ProgramEnvironment::from_file(file);
        let class_object = class_instance.to_meta_type(db, &env);
        if receiver.is_assignable_to(db, &env, class_instance)
            || receiver.is_assignable_to(db, &env, class_object)
        {
            return resolve_config_type(db, Modules::File(file), &type_path);
        }
    }

    None
}

/// How dotted names are resolved to modules.
#[derive(Clone, Copy)]
enum Modules<'db> {
    /// Resolve relative to an importing file, allowing the "desperate"
    /// fallback (used while type-checking that file).
    File(ProgramFile<'db>),
    /// Resolve without an importing file or desperate fallback (used to
    /// validate config entries up front, before any specific file is checked).
    Confident(Program<'db>),
}

impl<'db> Modules<'db> {
    fn environment(self) -> ProgramEnvironment<'db> {
        match self {
            Modules::File(file) => ProgramEnvironment::from_file(file),
            Modules::Confident(program) => ProgramEnvironment::from_program(program),
        }
    }
}

/// Resolve a config entry's *type path* (the value of a
/// `attribute-types` entry) to a [`Type`]. The value is parsed as a
/// type expression, so besides a plain dotted path it may be a
/// `Callable[[ArgType, ...], ReturnType]` (or `Callable[..., ReturnType]`),
/// with `typing.Callable` / `collections.abc.Callable` spellings accepted.
/// Argument and return types are themselves type expressions, resolved
/// recursively. Returns `None` if the expression uses an unsupported construct
/// or any referenced name cannot be resolved.
fn resolve_config_type<'db>(
    db: &'db dyn Db,
    modules: Modules<'db>,
    value: &str,
) -> Option<Type<'db>> {
    let parsed = parse_expression(value).ok()?;
    eval_type_expression(db, modules, parsed.expr())
}

fn eval_type_expression<'db>(
    db: &'db dyn Db,
    modules: Modules<'db>,
    expr: &ast::Expr,
) -> Option<Type<'db>> {
    match expr {
        // `None` denotes `NoneType` in a type expression.
        ast::Expr::NoneLiteral(_) => Some(Type::none(db, &modules.environment())),
        ast::Expr::Name(_) | ast::Expr::Attribute(_) => {
            resolve_dotted_instance(db, modules, &dotted_name(expr)?)
        }
        ast::Expr::Subscript(subscript) if is_callable_ref(&subscript.value) => {
            eval_callable(db, modules, subscript)
        }
        _ => None,
    }
}

/// Build a `Callable` type from a `Callable[<params>, <return>]` subscript.
fn eval_callable<'db>(
    db: &'db dyn Db,
    modules: Modules<'db>,
    subscript: &ast::ExprSubscript,
) -> Option<Type<'db>> {
    // `Callable` always takes exactly two arguments: a parameter list and a
    // return type.
    let ast::Expr::Tuple(arguments) = &*subscript.slice else {
        return None;
    };
    let [params_expr, return_expr] = &arguments.elts[..] else {
        return None;
    };

    let parameters = match params_expr {
        // `Callable[..., R]`: the parameter list is gradual (unknown).
        ast::Expr::EllipsisLiteral(_) => Parameters::unknown(),
        // `Callable[[A, B], R]`: a concrete, positional-only parameter list.
        ast::Expr::List(list) => {
            let mut params = Vec::with_capacity(list.elts.len());
            for elt in &list.elts {
                let param_ty = eval_type_expression(db, modules, elt)?;
                params.push(Parameter::positional_only(None).with_annotated_type(param_ty));
            }
            Parameters::standard(params)
        }
        _ => return None,
    };

    let return_ty = eval_type_expression(db, modules, return_expr)?;
    Some(Type::single_callable(
        db,
        Signature::new(parameters, return_ty),
    ))
}

/// Whether `expr` syntactically refers to `typing.Callable` (or the
/// `collections.abc` / `typing_extensions` spellings, or a bare `Callable`).
fn is_callable_ref(expr: &ast::Expr) -> bool {
    matches!(
        dotted_name(expr).as_deref(),
        Some(
            "Callable"
                | "typing.Callable"
                | "typing_extensions.Callable"
                | "collections.abc.Callable"
        )
    )
}

/// Reconstruct the dotted name from a `Name`/`Attribute` chain (e.g. `a.b.C`),
/// or `None` if the expression is not a simple dotted name.
fn dotted_name(expr: &ast::Expr) -> Option<String> {
    match expr {
        ast::Expr::Name(name) => Some(name.id.to_string()),
        ast::Expr::Attribute(attribute) => {
            let mut base = dotted_name(&attribute.value)?;
            base.push('.');
            base.push_str(attribute.attr.as_str());
            Some(base)
        }
        _ => None,
    }
}

fn resolve_dotted_instance<'db>(
    db: &'db dyn Db,
    modules: Modules<'db>,
    dotted: &str,
) -> Option<Type<'db>> {
    let (module_part, symbol_name) = split_dotted(dotted);
    let env = modules.environment();

    let class_type = if let Some(module_part) = module_part {
        let module_name = ModuleName::new(module_part)?;
        let module = match modules {
            Modules::File(file) => resolve_module(
                db,
                ImportingFile::File(file.file(db), env.resolver_environment(db)),
                &module_name,
            )?,
            Modules::Confident(program) => {
                resolve_module_confident(db, program.resolver_environment(db), &module_name)?
            }
        };
        let module_file = ProgramFile::new(db, module.file(db)?, env.program(db));
        imported_symbol(db, &env, Some(module_file), symbol_name, None)
            .place
            .ignore_possibly_undefined()?
    } else {
        builtins_symbol(db, &env, symbol_name)
            .place
            .ignore_possibly_undefined()?
    };

    class_type.to_instance_approximation(db, &env)
}

/// Whether a dotted *class path* (the key prefix of an `attribute-types`
/// entry) resolves, without a file-specific "desperate" fallback. Used to
/// validate config entries up front.
pub fn dotted_path_resolves<'db>(db: &'db dyn Db, program: Program<'db>, dotted: &str) -> bool {
    resolve_dotted_instance(db, Modules::Confident(program), dotted).is_some()
}

/// Whether a config entry's *type path* (a type expression such as a dotted
/// path or `Callable[[str], bool]`) resolves, without a file-specific
/// "desperate" fallback. Used to validate config entries up front.
pub fn config_type_resolves<'db>(db: &'db dyn Db, program: Program<'db>, value: &str) -> bool {
    resolve_config_type(db, Modules::Confident(program), value).is_some()
}

fn split_dotted(dotted: &str) -> (Option<&str>, &str) {
    match dotted.rsplit_once('.') {
        Some((module, symbol)) => (Some(module), symbol),
        None => (None, dotted),
    }
}
