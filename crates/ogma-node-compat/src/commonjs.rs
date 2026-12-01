use crate::error::NodeCompatError;
use crate::resolver::{ModuleFormat, ModuleIdentity, ResolvedNodeModule};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// State of one CommonJS module during its cache lifecycle.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CommonJsModuleState {
    /// The record is in the cache and its wrapper is currently evaluating.
    Evaluating,
    /// The wrapper completed successfully.
    Evaluated,
}

/// Cache record retained before a CommonJS wrapper is invoked.
#[derive(Clone, Debug)]
pub struct CommonJsModule<T> {
    identity: ModuleIdentity,
    filename: PathBuf,
    exports_alias: T,
    module_exports: T,
    state: CommonJsModuleState,
}

impl<T: Clone> CommonJsModule<T> {
    /// Returns this record's canonical cache identity.
    #[must_use]
    pub fn identity(&self) -> &ModuleIdentity {
        &self.identity
    }

    /// Returns the resolved filename used for __filename.
    #[must_use]
    pub fn filename(&self) -> &Path {
        &self.filename
    }

    /// Returns the parent directory used for __dirname.
    #[must_use]
    pub fn dirname(&self) -> &Path {
        self.filename.parent().unwrap_or_else(|| Path::new(""))
    }

    /// Returns the original exports argument passed to the wrapper.
    ///
    /// Reassigning module.exports does not mutate this original alias.
    #[must_use]
    pub fn exports_alias(&self) -> T {
        self.exports_alias.clone()
    }

    /// Returns the current module.exports value.
    #[must_use]
    pub fn module_exports(&self) -> T {
        self.module_exports.clone()
    }

    /// Replaces module.exports without changing the original exports alias.
    pub fn set_module_exports(&mut self, value: T) {
        self.module_exports = value;
    }

    /// Returns the current evaluation state.
    #[must_use]
    pub const fn state(&self) -> CommonJsModuleState {
        self.state
    }
}

/// Result of beginning a CommonJS require operation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BeginCommonJsLoad<T> {
    /// The caller must evaluate this module wrapper exactly once.
    Evaluate(ModuleIdentity),
    /// The module is already evaluating; return its current partial exports.
    InProgress(T),
    /// The module completed earlier; return its cached module.exports.
    Cached(T),
}

/// Realm-scoped CommonJS and builtin value cache.
///
/// Cache identity is canonical filename for CommonJS files and canonical
/// node:-prefixed identity for builtins. A CommonJS record is inserted before
/// wrapper evaluation so cycles observe partial exports.
pub struct CommonJsModuleCache<T> {
    modules: HashMap<ModuleIdentity, CommonJsModule<T>>,
    builtins: HashMap<ModuleIdentity, T>,
}

impl<T: Clone> CommonJsModuleCache<T> {
    /// Creates an empty cache for one loader/realm.
    #[must_use]
    pub fn new() -> Self {
        Self {
            modules: HashMap::new(),
            builtins: HashMap::new(),
        }
    }

    /// Begins a require operation and installs a new in-progress record if needed.
    pub fn begin(
        &mut self,
        resolved: &ResolvedNodeModule,
        initial_exports: T,
    ) -> Result<BeginCommonJsLoad<T>, NodeCompatError> {
        match resolved.format {
            ModuleFormat::EcmaScript => Err(NodeCompatError::new(
                "ERR_REQUIRE_ESM",
                "require() of ECMAScript modules is outside the initial compatibility profile",
            )),
            ModuleFormat::Builtin => {
                if !matches!(&resolved.identity, ModuleIdentity::Builtin(_)) {
                    return Err(NodeCompatError::new(
                        "ERR_OGMA_INVALID_MODULE_IDENTITY",
                        "builtin resolution did not provide a canonical builtin identity",
                    ));
                }
                let identity = resolved.identity.clone();
                self.builtins
                    .get(&identity)
                    .cloned()
                    .map(BeginCommonJsLoad::Cached)
                    .ok_or_else(|| {
                        NodeCompatError::new(
                            "ERR_OGMA_BUILTIN_UNAVAILABLE",
                            "the builtin is registered but its owning JavaScript adapter is not available",
                        )
                    })
            }
            ModuleFormat::CommonJs => {
                if !matches!(&resolved.identity, ModuleIdentity::File(_)) {
                    return Err(NodeCompatError::new(
                        "ERR_OGMA_INVALID_MODULE_IDENTITY",
                        "CommonJS file resolution did not provide a canonical filename identity",
                    ));
                }
                if let Some(module) = self.modules.get(&resolved.identity) {
                    return Ok(match module.state {
                        CommonJsModuleState::Evaluating => {
                            BeginCommonJsLoad::InProgress(module.module_exports())
                        }
                        CommonJsModuleState::Evaluated => {
                            BeginCommonJsLoad::Cached(module.module_exports())
                        }
                    });
                }
                let filename = resolved.filename.clone().ok_or_else(|| {
                    NodeCompatError::new(
                        "ERR_OGMA_INVALID_MODULE_IDENTITY",
                        "CommonJS file resolution did not return a canonical filename",
                    )
                })?;
                if resolved.identity != ModuleIdentity::File(filename.clone()) {
                    return Err(NodeCompatError::new(
                        "ERR_OGMA_INVALID_MODULE_IDENTITY",
                        "CommonJS cache identity does not match its canonical filename",
                    ));
                }
                self.modules.insert(
                    resolved.identity.clone(),
                    CommonJsModule {
                        identity: resolved.identity.clone(),
                        filename,
                        exports_alias: initial_exports.clone(),
                        module_exports: initial_exports,
                        state: CommonJsModuleState::Evaluating,
                    },
                );
                Ok(BeginCommonJsLoad::Evaluate(resolved.identity.clone()))
            }
        }
    }

    /// Executes one CommonJS require operation using a host-supplied wrapper evaluator.
    ///
    /// The cache record is inserted before the callback runs. Recursive calls
    /// made by the callback therefore observe partial exports for an in-progress
    /// cycle, while completed modules return their cached module.exports value.
    /// The callback compiles/executes the wrapper through the host's existing
    /// Runtime and ABI; this method owns only loader/cache ordering.
    ///
    /// A failed evaluation evicts the in-progress record so a later require can
    /// retry it. Successfully evaluated dependencies remain cached.
    pub fn require_with<E>(
        &mut self,
        resolved: &ResolvedNodeModule,
        initial_exports: T,
        evaluate: impl FnOnce(&mut Self, &ModuleIdentity) -> Result<(), E>,
    ) -> Result<T, E>
    where
        E: From<NodeCompatError>,
    {
        match self.begin(resolved, initial_exports).map_err(E::from)? {
            BeginCommonJsLoad::InProgress(exports) | BeginCommonJsLoad::Cached(exports) => {
                Ok(exports)
            }
            BeginCommonJsLoad::Evaluate(identity) => {
                if let Err(error) = evaluate(self, &identity) {
                    self.fail(&identity);
                    return Err(error);
                }
                self.complete(&identity).map_err(E::from)
            }
        }
    }

    /// Returns a mutable in-progress module scope for wrapper argument construction.
    pub fn evaluating_module_mut(
        &mut self,
        identity: &ModuleIdentity,
    ) -> Option<&mut CommonJsModule<T>> {
        self.modules
            .get_mut(identity)
            .filter(|module| module.state == CommonJsModuleState::Evaluating)
    }

    /// Completes an evaluating module and returns its final module.exports value.
    pub fn complete(&mut self, identity: &ModuleIdentity) -> Result<T, NodeCompatError> {
        let module = self.modules.get_mut(identity).ok_or_else(|| {
            NodeCompatError::new(
                "ERR_OGMA_MODULE_CACHE",
                "cannot complete a CommonJS module that is not in the cache",
            )
        })?;
        if module.state != CommonJsModuleState::Evaluating {
            return Err(NodeCompatError::new(
                "ERR_OGMA_MODULE_CACHE",
                "CommonJS module evaluation has already completed",
            ));
        }
        module.state = CommonJsModuleState::Evaluated;
        Ok(module.module_exports())
    }

    /// Removes a failed in-progress module so a later require can retry it.
    pub fn fail(&mut self, identity: &ModuleIdentity) -> bool {
        if self
            .modules
            .get(identity)
            .is_some_and(|module| module.state == CommonJsModuleState::Evaluating)
        {
            self.modules.remove(identity);
            true
        } else {
            false
        }
    }

    /// Registers a host-created builtin value under its canonical identity.
    pub fn cache_builtin(
        &mut self,
        resolved: &ResolvedNodeModule,
        value: T,
    ) -> Result<(), NodeCompatError> {
        if resolved.format != ModuleFormat::Builtin
            || !matches!(&resolved.identity, ModuleIdentity::Builtin(_))
            || resolved.filename.is_some()
        {
            return Err(NodeCompatError::new(
                "ERR_OGMA_MODULE_CACHE",
                "builtin values require a canonical builtin identity without a filename",
            ));
        }
        self.builtins.insert(resolved.identity.clone(), value);
        Ok(())
    }

    /// Returns the cached builtin value for a canonical identity.
    #[must_use]
    pub fn builtin(&self, identity: &ModuleIdentity) -> Option<T> {
        self.builtins.get(identity).cloned()
    }

    /// Returns the number of CommonJS file records currently retained.
    #[must_use]
    pub fn len(&self) -> usize {
        self.modules.len()
    }

    /// Returns true when no CommonJS file records are retained.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.modules.is_empty()
    }
}

impl<T: Clone> Default for CommonJsModuleCache<T> {
    fn default() -> Self {
        Self::new()
    }
}

/// Wraps source in the Node-style five-parameter CommonJS function scope.
///
/// This function only emits the source wrapper. An embedding host remains
/// responsible for compiling/executing it and supplying require, module,
/// exports, __filename and __dirname values from the corresponding cache
/// record. It intentionally does not claim support for require(esm).
#[must_use]
pub fn wrap_commonjs_source(source: &str) -> String {
    let mut wrapped = String::with_capacity(source.len().saturating_add(96));
    wrapped.push_str("(function (exports, require, module, __filename, __dirname) {\n");
    wrapped.push_str(source);
    if !source.ends_with('\n') {
        wrapped.push('\n');
    }
    wrapped.push_str("})");
    wrapped
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resolved(path: &str, format: ModuleFormat) -> ResolvedNodeModule {
        let filename = PathBuf::from(path);
        ResolvedNodeModule {
            identity: ModuleIdentity::File(filename.clone()),
            format,
            filename: Some(filename),
            package: None,
        }
    }

    #[test]
    fn wrapper_uses_the_node_five_parameter_scope() {
        let wrapped = wrap_commonjs_source("module.exports = exports;");
        assert!(
            wrapped.starts_with("(function (exports, require, module, __filename, __dirname) {")
        );
        assert!(wrapped.ends_with("\n})"));
        assert!(wrapped.contains("module.exports = exports;"));
    }

    #[test]
    fn module_exports_reassignment_does_not_reassign_exports_alias() {
        let resource = resolved("/virtual/fixture.cjs", ModuleFormat::CommonJs);
        let mut cache = CommonJsModuleCache::new();
        let BeginCommonJsLoad::Evaluate(identity) = cache.begin(&resource, 1_u32).expect("begin")
        else {
            panic!("first request must start evaluation");
        };
        let module = cache
            .evaluating_module_mut(&identity)
            .expect("module scope");
        module.set_module_exports(2);
        assert_eq!(module.exports_alias(), 1);
        assert_eq!(module.module_exports(), 2);
        assert_eq!(cache.complete(&identity).expect("complete"), 2);
    }

    #[test]
    fn require_with_evaluates_once_and_returns_final_exports_on_cache_hit() {
        let resource = resolved("/virtual/require.cjs", ModuleFormat::CommonJs);
        let mut cache = CommonJsModuleCache::new();
        let mut evaluations = 0_u32;
        let first = cache
            .require_with(&resource, 1_u32, |cache, identity| {
                evaluations += 1;
                cache
                    .evaluating_module_mut(identity)
                    .expect("module is evaluating")
                    .set_module_exports(2);
                Ok::<(), NodeCompatError>(())
            })
            .expect("first require");
        let second = cache
            .require_with(
                &resource,
                0_u32,
                |_cache, _identity| -> Result<(), NodeCompatError> {
                    panic!("cached module must not be evaluated again");
                },
            )
            .expect("cached require");
        assert_eq!(first, 2);
        assert_eq!(second, 2);
        assert_eq!(evaluations, 1);
    }

    #[test]
    fn require_with_returns_partial_exports_for_recursive_cycle() {
        let first = resolved("/virtual/first.cjs", ModuleFormat::CommonJs);
        let second = resolved("/virtual/second.cjs", ModuleFormat::CommonJs);
        let mut cache = CommonJsModuleCache::new();

        let exports = cache
            .require_with(&first, "first initial", |cache, first_id| {
                cache
                    .evaluating_module_mut(first_id)
                    .expect("first module")
                    .set_module_exports("first partial");
                let second_exports =
                    cache.require_with(&second, "second initial", |cache, second_id| {
                        let cycle_exports = cache.require_with(
                            &first,
                            "ignored initial",
                            |_cache, _identity| {
                                panic!("cycle must observe the in-progress first module");
                            },
                        )?;
                        assert_eq!(cycle_exports, "first partial");
                        cache
                            .evaluating_module_mut(second_id)
                            .expect("second module")
                            .set_module_exports("second final");
                        Ok::<(), NodeCompatError>(())
                    })?;
                assert_eq!(second_exports, "second final");
                cache
                    .evaluating_module_mut(first_id)
                    .expect("first module")
                    .set_module_exports("first final");
                Ok::<(), NodeCompatError>(())
            })
            .expect("first module completes");
        assert_eq!(exports, "first final");
    }

    #[test]
    fn require_with_evaluation_failure_evicts_module_for_retry() {
        let resource = resolved("/virtual/retry.cjs", ModuleFormat::CommonJs);
        let mut cache = CommonJsModuleCache::new();
        let failure = cache.require_with(&resource, 1_u32, |_cache, _identity| {
            Err::<(), _>(NodeCompatError::new("ERR_TEST_EVALUATION", "test failure"))
        });
        assert_eq!(
            failure.expect_err("evaluation fails").code(),
            "ERR_TEST_EVALUATION"
        );
        let retried = cache
            .require_with(&resource, 2_u32, |cache, identity| {
                cache
                    .evaluating_module_mut(identity)
                    .expect("retry module")
                    .set_module_exports(3);
                Ok::<(), NodeCompatError>(())
            })
            .expect("retry succeeds");
        assert_eq!(retried, 3);
    }

    #[test]
    fn in_progress_cycle_observes_partial_exports_and_completed_load_is_cached() {
        let resource = resolved("/virtual/cycle.cjs", ModuleFormat::CommonJs);
        let mut cache = CommonJsModuleCache::new();
        let BeginCommonJsLoad::Evaluate(identity) =
            cache.begin(&resource, vec!["partial"]).expect("begin")
        else {
            panic!("first request must begin evaluation");
        };
        assert_eq!(
            cache.begin(&resource, Vec::<&str>::new()).expect("cycle"),
            BeginCommonJsLoad::InProgress(vec!["partial"])
        );
        cache
            .evaluating_module_mut(&identity)
            .expect("module")
            .set_module_exports(vec!["complete"]);
        cache.complete(&identity).expect("complete");
        assert_eq!(
            cache.begin(&resource, Vec::<&str>::new()).expect("cache"),
            BeginCommonJsLoad::Cached(vec!["complete"])
        );
    }

    #[test]
    fn failed_module_is_removed_for_a_later_retry() {
        let resource = resolved("/virtual/fail.cjs", ModuleFormat::CommonJs);
        let mut cache = CommonJsModuleCache::new();
        let BeginCommonJsLoad::Evaluate(identity) = cache.begin(&resource, 1).expect("begin")
        else {
            panic!("first request must begin evaluation");
        };
        assert!(cache.fail(&identity));
        assert!(matches!(
            cache.begin(&resource, 2).expect("retry"),
            BeginCommonJsLoad::Evaluate(_)
        ));
    }

    #[test]
    fn require_esm_fails_closed() {
        let resource = resolved("/virtual/esm.mjs", ModuleFormat::EcmaScript);
        let mut cache = CommonJsModuleCache::new();
        assert_eq!(
            cache
                .begin(&resource, ())
                .expect_err("require esm rejected")
                .code(),
            "ERR_REQUIRE_ESM"
        );
    }

    #[test]
    fn builtin_identity_is_shared_by_bare_alias_and_node_prefixed_name() {
        let bare = ResolvedNodeModule {
            identity: ModuleIdentity::Builtin("node:util".to_owned()),
            format: ModuleFormat::Builtin,
            filename: None,
            package: None,
        };
        let prefixed = bare.clone();
        let mut cache = CommonJsModuleCache::new();
        cache.cache_builtin(&bare, "shared").expect("builtin cache");
        assert_eq!(cache.builtin(&prefixed.identity), Some("shared"));
        assert_eq!(bare.identity, prefixed.identity);
    }
}
