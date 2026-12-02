//! Support for the `names-to-types` analysis option: a project-wide mapping
//! that declares the implicit type of names.
//!
//! Configured in `pyproject.toml` (or `ty.toml`) under
//! `[tool.ty.analysis.names-to-types]`, as a table whose keys are Python
//! identifiers and whose values are dotted paths to a class. The mapping is
//! attached to [`crate::AnalysisSettings`] and accessed per-file via
//! [`crate::Db::analysis_settings`].

use rustc_hash::FxHashMap;

use ty_module_resolver::{ImportingFile, ModuleName, file_to_module, resolve_module};
use ty_python_core::ProgramFile;

use crate::place::{builtins_symbol, imported_symbol};
use crate::types::Type;
use crate::{Db, ProgramEnvironment};

/// A set of `name -> dotted-type` entries that apply to a project.
#[derive(Debug, Default, Clone, PartialEq, Eq, get_size2::GetSize)]
pub struct NamesToTypesMap {
    entries: FxHashMap<String, String>,
}

impl NamesToTypesMap {
    pub fn from_entries<I, K, V>(iter: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        Self {
            entries: iter
                .into_iter()
                .map(|(k, v)| (k.into(), v.into()))
                .collect(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub(crate) fn get(&self, name: &str) -> Option<&str> {
        self.entries.get(name).map(String::as_str)
    }
}

/// Resolve a `name` to a `Type` using the names-to-types mapping that applies
/// to `file`, if any. Returns `None` if there is no entry for `name`, or if the
/// dotted path in the mapping cannot be resolved to a class.
pub(crate) fn resolve_implicit_declared_type<'db>(
    db: &'db dyn Db,
    file: ProgramFile<'db>,
    name: &str,
) -> Option<Type<'db>> {
    let type_path = db
        .analysis_settings(file.file(db))
        .names_to_types
        .get(name)?;
    // Cloning is necessary because the borrow from `db` is invalidated by the
    // subsequent `resolve_module` / `imported_symbol` calls (which also touch
    // the db).
    let type_path = type_path.to_owned();
    if !applies_to_file(db, file) {
        return None;
    }
    resolve_dotted_type(db, file, &type_path)
}

/// Whether the mapping applies to the code in `file`.
///
/// The mapping is a statement about *the project's own* code, so it only
/// applies to first-party files. Applying it to installed third-party code or
/// to the standard library would rewrite types the project doesn't own: with
/// `path = "builtins.str"` configured, Django's own `path = partial(_path,
/// ...)` in `django/urls/conf.py` would be declared as `str`, and every
/// project file doing `from django.urls import path` would see a `str`.
///
/// A file that drops in and out of the mapping as it is saved would be worse
/// than the alternative, so an unsaved buffer keeps it (see
/// [`file_is_first_party`]).
fn applies_to_file<'db>(db: &'db dyn Db, file: ProgramFile<'db>) -> bool {
    file_is_first_party(db, file)
}

/// Whether `file` belongs to the project rather than to a dependency.
///
/// Files that resolve to no module at all (an unsaved editor buffer, a script
/// outside every search path) count as the project's: they are the user's own
/// code in every case we know of.
pub(crate) fn file_is_first_party<'db>(db: &'db dyn Db, file: ProgramFile<'db>) -> bool {
    if file.file(db).path(db).is_vendored_path() {
        return false;
    }
    match file_to_module(db, file.resolver_file(db)).and_then(|module| module.search_path(db)) {
        Some(search_path) => search_path.is_first_party(),
        None => true,
    }
}

fn resolve_dotted_type<'db>(
    db: &'db dyn Db,
    file: ProgramFile<'db>,
    dotted: &str,
) -> Option<Type<'db>> {
    let env = ProgramEnvironment::from_file(file);
    let (module_part, symbol_name) = match dotted.rsplit_once('.') {
        Some((module, symbol)) => (Some(module), symbol),
        None => (None, dotted),
    };

    let class_type = if let Some(module_part) = module_part {
        let module_name = ModuleName::new(module_part)?;
        let module = resolve_module(
            db,
            ImportingFile::File(file.file(db), env.resolver_environment(db)),
            &module_name,
        )?;
        let module_file = ProgramFile::new(db, module.file(db)?, env.program(db));
        imported_symbol(db, &env, Some(module_file), symbol_name, None)
            .place
            .ignore_possibly_undefined()?
    } else {
        // Bare name: fall back to the `builtins` namespace.
        builtins_symbol(db, &env, symbol_name)
            .place
            .ignore_possibly_undefined()?
    };

    class_type.to_instance_approximation(db, &env)
}
