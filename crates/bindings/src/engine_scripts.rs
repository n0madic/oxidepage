//! The engine's own scripts, compiled once for the whole process (ADR-0051).
//!
//! Every realm runs them: a page, an `<iframe>`, an isolated world, a worker.
//! Parsing them took more than half of what starting a realm costs, and it came
//! out the same every time.

use std::sync::OnceLock;

use oxidepage_js::{CompiledScript, JsError, JsScope, JsValue};

/// Yields a function of the natives, which installs the helpers everything else
/// is built with.
pub(crate) static BOOTSTRAP: EngineScript =
    EngineScript::new("oxidepage:bootstrap.js", include_str!("bootstrap.js"));
/// The Streams Standard (ADR-0048): a function `installLateGlobals` calls.
pub(crate) static STREAMS: EngineScript =
    EngineScript::new("oxidepage:streams.js", include_str!("streams.js"));
/// The walk behind structured clone (ADR-0049), run the first time a realm
/// clones anything.
pub(crate) static CLONE: EngineScript =
    EngineScript::new("oxidepage:clone.js", include_str!("clone.js"));
/// The names of the Internationalization API (ADR-0062), a function of what
/// loads the rest.
#[cfg(feature = "intl")]
pub(crate) static INTL_NAMES: EngineScript =
    EngineScript::new("oxidepage:intl_names.js", include_str!("intl_names.js"));
/// What is behind those names, run the first time a realm uses one of them.
#[cfg(feature = "intl")]
pub(crate) static INTL: EngineScript =
    EngineScript::new("oxidepage:intl.js", include_str!("intl.js"));

/// Whether a script of that name is the engine's own and no part of the page.
pub(crate) fn is_engine_script(name: &str) -> bool {
    [
        &BOOTSTRAP,
        &STREAMS,
        &CLONE,
        #[cfg(feature = "intl")]
        &INTL_NAMES,
        #[cfg(feature = "intl")]
        &INTL,
    ]
    .iter()
    .any(|script| script.name == name)
}

pub(crate) struct EngineScript {
    name: &'static str,
    source: &'static str,
    compiled: OnceLock<CompiledScript>,
}

impl EngineScript {
    const fn new(name: &'static str, source: &'static str) -> Self {
        Self {
            name,
            source,
            compiled: OnceLock::new(),
        }
    }

    /// Runs the script in the realm of `scope` and returns what it evaluates to.
    pub(crate) fn run(&self, scope: &dyn JsScope) -> Result<JsValue, JsError> {
        let compiled = match self.compiled.get() {
            Some(compiled) => compiled,
            // Outside the cell, so that a failure is this realm's alone and the
            // next one tries again. Two threads may both compile; the text is
            // the same, and whichever is done first is the one kept.
            None => {
                let compiled = CompiledScript::compile(self.source, self.name)?;
                self.compiled.get_or_init(|| compiled)
            }
        };
        scope.run(compiled)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use oxidepage_js::{JsEngine, JsRealm, QuickJsEngine, RealmOptions};

    #[test]
    fn a_script_is_compiled_once_and_a_failure_is_not_kept() {
        static GOOD: EngineScript = EngineScript::new("good.js", "(() => 1)");
        static BAD: EngineScript = EngineScript::new("bad.js", "(");
        let realm = || QuickJsEngine.new_realm(RealmOptions::default()).unwrap();
        assert!(GOOD.compiled.get().is_none());
        realm()
            .with_scope(|scope| GOOD.run(scope).map(drop))
            .unwrap();
        let kept: *const CompiledScript = GOOD.compiled.get().expect("kept");
        realm()
            .with_scope(|scope| GOOD.run(scope).map(drop))
            .unwrap();
        assert!(std::ptr::eq(kept, GOOD.compiled.get().unwrap()));
        for _ in 0..2 {
            assert!(realm().with_scope(|scope| BAD.run(scope).is_err()));
            assert!(BAD.compiled.get().is_none());
        }
    }
}
