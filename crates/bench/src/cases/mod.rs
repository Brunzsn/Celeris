#![forbid(unsafe_code)]

/// Define a language benchmark case whose script body lives at
/// `fixtures/scripts/<group>/<name>.lv`, embedded at compile time.
macro_rules! script_case {
    ($group:literal, $name:literal) => {
        $crate::cases::case(
            $group,
            $name,
            include_str!(concat!(
                "../../fixtures/scripts/",
                $group,
                "/",
                $name,
                ".lv"
            )),
        )
    };
}

/// Like `script_case!`, but marked timing-only: excluded from the exact
/// allocation report because its allocation ordering/count is not stable
/// across runs (for example async task suspension/collector traversal).
macro_rules! timing_only_script_case {
    ($group:literal, $name:literal) => {
        $crate::cases::timing_case(
            $group,
            $name,
            include_str!(concat!(
                "../../fixtures/scripts/",
                $group,
                "/",
                $name,
                ".lv"
            )),
        )
    };
}

/// Like `script_case!`, but runs in the fixture project under `fixtures/project`.
macro_rules! project_script_case {
    ($group:literal, $name:literal) => {
        $crate::cases::project_case(
            $group,
            $name,
            include_str!(concat!(
                "../../fixtures/scripts/",
                $group,
                "/",
                $name,
                ".lv"
            )),
        )
    };
}

mod collections;
mod core_lang;
mod runtime;

/// One Levitas microbenchmark script.
#[derive(Debug, Clone, Copy)]
pub struct ScriptCase {
    /// Criterion benchmark group name.
    pub group: &'static str,
    /// Benchmark id inside the group.
    pub name: &'static str,
    /// Complete Levitas program, embedded from
    /// `fixtures/scripts/<group>/<name>.lv`. The loop counts inside are chosen
    /// so one execution is a meaningful microbenchmark rather than a single op.
    pub source: &'static str,
    /// Optional fixture project root relative to `fixtures/`.
    pub root: Option<&'static str>,
    /// Whether the allocation report can compare this script's exact
    /// allocation counts across runs. Scripts whose allocation timing/order
    /// varies with scheduler or hash-map iteration are timing-only.
    pub allocations: bool,
}

pub(crate) fn case(group: &'static str, name: &'static str, source: &'static str) -> ScriptCase {
    ScriptCase {
        group,
        name,
        source,
        root: None,
        allocations: true,
    }
}

pub(crate) fn timing_case(
    group: &'static str,
    name: &'static str,
    source: &'static str,
) -> ScriptCase {
    ScriptCase {
        allocations: false,
        ..case(group, name, source)
    }
}

pub(crate) fn project_case(
    group: &'static str,
    name: &'static str,
    source: &'static str,
) -> ScriptCase {
    ScriptCase {
        group,
        name,
        source,
        root: Some("project"),
        allocations: true,
    }
}

/// Every language-level microbenchmark script.
pub fn script_cases() -> Vec<ScriptCase> {
    let mut cases = Vec::new();
    cases.extend(core_lang::cases());
    cases.extend(collections::cases());
    cases.extend(runtime::cases());
    cases
}
